//! 单次批量下载的状态与四个阶段（Python `_BatchDownloadRun` 与 `DownloadSelectionOwner` 的准备、电影阶段）。

use std::collections::{BTreeSet, HashSet};

use indexmap::IndexMap;
use mp_history::download_failure::DownloadFailureSnapshot;
use mp_history::download_pending::DownloadPendingSnapshot;
use mp_meta::MediaType;
use mp_torrent::TorrentContent;
use tracing::{debug, info, warn};

use super::selection::{
    NoExists, NotExistMediaInfo, allows_full_pack, allows_full_season, apply_allowed_episodes,
    get_no_exist_media, get_required_episodes, get_season_episodes, requires_complete_coverage,
    update_no_exists_episodes, update_no_exists_seasons,
};
use super::{BatchOptions, BatchPort, torrent_episodes};
use crate::pending::ConfirmedPendingDownload;
use crate::records::failure::{
    ExistingTaskRejection, FailureContext, build_download_failure_fingerprint, download_failure_ttl,
};
use crate::records::pending::{
    build_pending_target_key, pending_blocked_tv_scope, pending_blocks_movie,
};
use crate::records::{build_media_key, download_scope, format_ranges, is_subscribe_source};
use crate::submission::chain::{is_unconfirmed_download_message, record_parts};
use crate::submission::context::{media_title_year, record_media};
use crate::submission::{DownloadContext, SubmissionError, SubmitArgs, SubscriptionGovernance};

/// `MediaType.TV.value`。
const TV_PREFIX: &str = "电视剧:";

/// 单资源提交结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Submitted {
    Accepted,
    Unconfirmed,
    Rejected,
}

/// 已下载的资源：本批候选（按位置）或刚确认转正的待确认任务。
#[derive(Debug, Clone)]
enum Downloaded {
    Candidate(usize),
    Confirmed(Box<DownloadContext>),
}

fn torrent_title(context: &DownloadContext) -> String {
    context
        .torrent
        .as_ref()
        .and_then(crate::submission::TorrentInfo::title)
        .unwrap_or_else(|| "未知资源".to_owned())
}

fn org_string(context: &DownloadContext) -> String {
    context
        .meta
        .as_ref()
        .and_then(|meta| meta.org_string.clone())
        .unwrap_or_else(|| "None".to_owned())
}

fn is_tv(context: &DownloadContext) -> bool {
    context
        .media
        .as_ref()
        .and_then(mp_recognize::MediaInfo::media_type)
        == Some(MediaType::Tv)
}

/// `_matches_media_identity`：媒体是否命中来源与原生编号组成的统一身份键。
fn matches_media_identity(context: &DownloadContext, media_key: &str) -> bool {
    context.media.as_ref().is_some_and(|media| {
        media.identity().is_some_and(|(source, id)| {
            let key = build_media_key(Some(&source), Some(&id));
            !key.is_empty() && key == media_key
        })
    })
}

/// `_build_download_failure_fingerprint(context)`（普通失败指纹）。
fn failure_fingerprint(context: &DownloadContext) -> Option<String> {
    let (media, meta, torrent) = record_parts(context);
    build_download_failure_fingerprint(
        FailureContext {
            media: media.as_ref(),
            meta: meta.as_ref(),
            torrent: torrent.as_ref(),
        },
        false,
        None,
        "",
    )
}

/// `_log_download_failure_cooldown`。
fn log_cooldown(context: &DownloadContext, failure: Option<&DownloadFailureSnapshot>) {
    let title = torrent_title(context);
    let reason = failure
        .and_then(|f| f.error_message.clone())
        .filter(|r| !r.is_empty())
        .unwrap_or_else(|| "未知原因".to_owned());
    if let Some(retry_at) = failure
        .and_then(|f| f.next_retry_at.clone())
        .filter(|r| !r.is_empty())
    {
        info!(
            "{title} 暂时跳过该资源（原因：{reason}），将于 {retry_at} 后重试，本次继续尝试其他资源"
        );
    } else {
        info!("{title} 暂时跳过该资源（原因：{reason}），本次继续尝试其他资源");
    }
}

/// `_confirmed_batch_contexts`：排除待人工确认的资源。
fn confirmed_batch_contexts(contexts: Vec<DownloadContext>) -> Vec<DownloadContext> {
    let total = contexts.len();
    let confirmed: Vec<DownloadContext> = contexts
        .into_iter()
        .filter(|context| matches!(context.match_status.as_deref(), None | Some("exact")))
        .collect();
    if confirmed.len() != total {
        warn!(
            "跳过 {} 个待人工确认的资源，不参与自动批量下载",
            total - confirmed.len()
        );
    }
    confirmed
}

fn set_display(items: &BTreeSet<i64>) -> String {
    let inner: Vec<String> = items.iter().map(ToString::to_string).collect();
    format!("{{{}}}", inner.join(", "))
}

pub(super) struct BatchRun<'a> {
    port: &'a dyn BatchPort,
    options: &'a BatchOptions,
    governance: Option<&'a dyn SubscriptionGovernance>,
    allowed_episodes: Option<BTreeSet<i64>>,
    pub(super) contexts: Vec<DownloadContext>,
    pub(super) no_exists: NoExists,
    downloaded: Vec<Downloaded>,
    failures: IndexMap<String, Option<DownloadFailureSnapshot>>,
    target_failures: HashSet<(usize, BTreeSet<i64>)>,
    pending_records: Vec<DownloadPendingSnapshot>,
    confirmed_pending: Vec<ConfirmedPendingDownload>,
    unconfirmed_seasons: HashSet<(String, i64)>,
    unconfirmed_episodes: HashSet<(String, i64, i64)>,
    custom_words: Option<Vec<String>>,
}

impl<'a> BatchRun<'a> {
    pub(super) fn new(
        port: &'a dyn BatchPort,
        contexts: Vec<DownloadContext>,
        no_exists: NoExists,
        options: &'a BatchOptions,
        governance: Option<&'a dyn SubscriptionGovernance>,
        allowed_episodes: Option<BTreeSet<i64>>,
    ) -> Self {
        let custom_words = options
            .custom_words
            .as_deref()
            .filter(|words| !words.is_empty())
            .map(mp_torrent::domain::py_splitlines);
        Self {
            port,
            options,
            governance,
            allowed_episodes,
            contexts,
            no_exists,
            downloaded: Vec::new(),
            failures: IndexMap::new(),
            target_failures: HashSet::new(),
            pending_records: Vec::new(),
            confirmed_pending: Vec::new(),
            unconfirmed_seasons: HashSet::new(),
            unconfirmed_episodes: HashSet::new(),
            custom_words,
        }
    }

    /// 已下载的上下文（按下载顺序）。
    pub(super) fn downloaded(&self) -> Vec<DownloadContext> {
        self.downloaded
            .iter()
            .map(|item| match item {
                Downloaded::Candidate(index) => self.contexts[*index].clone(),
                Downloaded::Confirmed(context) => (**context).clone(),
            })
            .collect()
    }

    /// `context in self.downloaded`（Python 按值比较）。
    fn is_downloaded(&self, index: usize) -> bool {
        let context = &self.contexts[index];
        self.downloaded.iter().any(|item| match item {
            Downloaded::Candidate(other) => *other == index || self.contexts[*other] == *context,
            Downloaded::Confirmed(other) => **other == *context,
        })
    }

    /// `run`：准备候选，核对关联待确认提交，再依次匹配电影、整季、完整集和拆包补集。
    pub(super) async fn run(&mut self) -> Result<(), SubmissionError> {
        self.prepare().await;
        // 插件可替换整个候选列表，批次范围必须独立保留并作用于最终候选。
        if let Some(allowed) = self.allowed_episodes.clone() {
            for context in &mut self.contexts {
                if is_tv(context) {
                    let effective = apply_allowed_episodes(&allowed, context);
                    context.allowed_episodes = Some(effective);
                }
            }
        }
        self.reconcile_batch_pending().await?;
        self.download_movies().await?;
        if !self.no_exists.is_empty() {
            self.download_whole_seasons().await?;
        }
        if !self.no_exists.is_empty() {
            self.download_episode_packs().await?;
        }
        if !self.no_exists.is_empty() {
            self.download_partial_packs().await?;
        }
        info!(
            "成功下载种子数：{}，剩余未下载的剧集：{:?}",
            self.downloaded.len(),
            self.no_exists
        );
        Ok(())
    }

    /// `_prepare_batch_download_contexts`：资源选择、排序与失败冷却准备。
    async fn prepare(&mut self) {
        let contexts = confirmed_batch_contexts(std::mem::take(&mut self.contexts));
        if contexts.is_empty() {
            return;
        }
        debug!(
            "Initial contexts: {} items, Downloader: {:?}",
            contexts.len(),
            self.options.downloader
        );
        let contexts = match self
            .port
            .resource_selection(
                &contexts,
                self.options.downloader.as_deref(),
                self.options.source.as_deref(),
            )
            .await
        {
            Some(updated) => {
                debug!("Contexts updated by event: {} items", updated.len());
                updated
            }
            None => contexts,
        };
        self.contexts = self
            .port
            .sort_contexts(confirmed_batch_contexts(contexts))
            .await;
        self.failures = self.active_failures().await;
    }

    /// `_active_download_failure_fingerprints`：只对订阅来源查询普通失败与整包退避。
    async fn active_failures(&self) -> IndexMap<String, Option<DownloadFailureSnapshot>> {
        let source = self.options.source.as_deref();
        if !is_subscribe_source(source) {
            return IndexMap::new();
        }
        let mut related: IndexMap<String, Vec<String>> = IndexMap::new();
        for context in &self.contexts {
            let Some(fingerprint) = failure_fingerprint(context) else {
                continue;
            };
            let (media, meta, torrent) = record_parts(context);
            let scope = download_scope(self.options.downloader.as_deref(), torrent.as_ref());
            let extras: Vec<String> = build_download_failure_fingerprint(
                FailureContext {
                    media: media.as_ref(),
                    meta: meta.as_ref(),
                    torrent: torrent.as_ref(),
                },
                true,
                source,
                &scope,
            )
            .into_iter()
            .collect();
            related.insert(fingerprint, extras);
        }
        let mut fingerprints: Vec<String> = Vec::new();
        for (fingerprint, extras) in &related {
            for item in std::iter::once(fingerprint).chain(extras) {
                if !fingerprints.contains(item) {
                    fingerprints.push(item.clone());
                }
            }
        }
        if fingerprints.is_empty() {
            return IndexMap::new();
        }
        let records = match self.port.active_failures(&fingerprints).await {
            Ok(records) => records,
            Err(error) => {
                tracing::error!("查询下载失败冷却失败：{error}");
                return IndexMap::new();
            }
        };
        let mut active = IndexMap::new();
        for (fingerprint, extras) in related {
            if let Some(record) = std::iter::once(&fingerprint)
                .chain(&extras)
                .find_map(|item| records.get(item))
            {
                active.insert(fingerprint, Some(record.clone()));
            }
        }
        active
    }

    /// `_reconcile_batch_pending`：提交新候选前核对本批关联媒体的待确认提交，并建立本批防重保护。
    async fn reconcile_batch_pending(&mut self) -> Result<(), SubmissionError> {
        let mut target_keys: Vec<String> = Vec::new();
        for context in &self.contexts {
            let Some(media) = context.media.as_ref() else {
                continue;
            };
            let key = build_pending_target_key(Some(&record_media(media)));
            if !key.is_empty() && !target_keys.contains(&key) {
                target_keys.push(key);
            }
        }
        for media_key in self.no_exists.keys() {
            let tv_key = format!("{TV_PREFIX}{media_key}");
            if !target_keys.contains(&tv_key) {
                target_keys.push(tv_key);
            }
        }
        if target_keys.is_empty() {
            return Ok(());
        }
        let reconciled = self.port.reconcile_pending(&target_keys).await?;
        self.pending_records = reconciled.still_pending;
        self.confirmed_pending = reconciled.confirmed;
        self.apply_confirmed_pending();
        self.apply_tv_pending_guards();
        Ok(())
    }

    /// `_apply_confirmed_pending_to_batch`：同源刚确认转正的任务纳入已下载结果并扣减缺集。
    fn apply_confirmed_pending(&mut self) {
        let batch_source = self.options.source.clone();
        let confirmed = std::mem::take(&mut self.confirmed_pending);
        for item in &confirmed {
            let record = &item.record;
            let same_source = record.source == batch_source;
            if same_source {
                self.downloaded
                    .push(Downloaded::Confirmed(Box::new(item.context.clone())));
            }
            if record.media_type.as_deref() != Some(MediaType::Tv.as_str()) {
                continue;
            }
            self.apply_confirmed_tv_pending(record, same_source);
        }
        self.confirmed_pending = confirmed;
    }

    /// `_apply_confirmed_tv_pending`。
    fn apply_confirmed_tv_pending(&mut self, record: &DownloadPendingSnapshot, deduct: bool) {
        let Some(media_key) = record.target_key.strip_prefix(TV_PREFIX) else {
            return;
        };
        let media_key = media_key.to_owned();
        let Some(seasons) = self.no_exists.get(&media_key).filter(|s| !s.is_empty()) else {
            return;
        };
        let season_keys: Vec<i64> = seasons.keys().copied().collect();
        let mut covered = record.covered_seasons();
        if covered.is_empty() {
            covered.clone_from(&season_keys);
        }
        let episodes: Vec<i64> = record.episodes.clone().unwrap_or_default();
        if episodes.is_empty() {
            if deduct {
                update_no_exists_seasons(&mut self.no_exists, &media_key, &season_keys, &covered);
            } else {
                for season in covered {
                    self.unconfirmed_seasons.insert((media_key.clone(), season));
                }
            }
            return;
        }
        let current: BTreeSet<i64> = episodes.iter().copied().collect();
        for season in covered {
            let Some(info) = get_no_exist_media(&self.no_exists, &media_key, season) else {
                continue;
            };
            if deduct {
                let needed = info.needed_episodes();
                update_no_exists_episodes(
                    &mut self.no_exists,
                    &media_key,
                    season,
                    &needed,
                    &current,
                );
            } else {
                for episode in &episodes {
                    self.unconfirmed_episodes
                        .insert((media_key.clone(), season, *episode));
                }
            }
        }
    }

    /// `_apply_tv_pending_guards`：按仍待确认的记录填充本批电视剧季、集防重集合。
    fn apply_tv_pending_guards(&mut self) {
        if self.pending_records.is_empty() || self.no_exists.is_empty() {
            return;
        }
        for (media_key, seasons) in &self.no_exists {
            let tv_key = format!("{TV_PREFIX}{media_key}");
            for season in seasons.keys() {
                let (whole, blocked) =
                    pending_blocked_tv_scope(&self.pending_records, &tv_key, *season);
                if whole {
                    self.unconfirmed_seasons
                        .insert((media_key.clone(), *season));
                } else {
                    for episode in blocked {
                        self.unconfirmed_episodes
                            .insert((media_key.clone(), *season, episode));
                    }
                }
            }
        }
    }

    fn unconfirmed_episodes_for(&self, media_key: &str, season: i64) -> BTreeSet<i64> {
        self.unconfirmed_episodes
            .iter()
            .filter(|(key, s, _)| key == media_key && *s == season)
            .map(|(_, _, episode)| *episode)
            .collect()
    }

    /// `_in_failure_cooldown`：按持久化或本批失败指纹拦截候选。
    fn in_failure_cooldown(&self, index: usize) -> bool {
        let context = &self.contexts[index];
        if let Some(fingerprint) = failure_fingerprint(context)
            && let Some(failure) = self.failures.get(&fingerprint)
        {
            log_cooldown(context, failure.as_ref());
            return true;
        }
        false
    }

    /// `_remember_failure`：按当前识别集数记录本批失败。
    fn remember_failure(&mut self, index: usize) {
        if let Some(fingerprint) = failure_fingerprint(&self.contexts[index]) {
            self.failures.insert(fingerprint, None);
        }
    }

    fn submit_args(
        &self,
        torrent_content: Option<TorrentContent>,
        episodes: Option<BTreeSet<i64>>,
    ) -> SubmitArgs {
        SubmitArgs {
            torrent_content,
            episodes,
            channel: self.options.channel.clone(),
            source: self.options.source.clone(),
            downloader: self.options.downloader.clone(),
            save_path: self.options.save_path.clone(),
            userid: self.options.userid.clone(),
            username: self.options.username.clone(),
            custom_words: self.options.custom_words.clone(),
            ..SubmitArgs::default()
        }
    }

    /// `_submit`：提交单个资源，区分受理、受理未确认与拒绝。只针对这几集的拒绝只记“候选 + 目标集”。
    async fn submit(
        &mut self,
        index: usize,
        torrent_content: Option<TorrentContent>,
        episodes: Option<BTreeSet<i64>>,
    ) -> Result<Submitted, SubmissionError> {
        let key = (index, episodes.clone().unwrap_or_default());
        if self.target_failures.contains(&key) {
            info!(
                "{} 本批已因同样的目标被拒绝，跳过",
                torrent_title(&self.contexts[index])
            );
            return Ok(Submitted::Rejected);
        }
        let args = self.submit_args(torrent_content, episodes);
        let outcome = self
            .port
            .download_single(&mut self.contexts[index], &args, self.governance)
            .await?;
        if outcome.hash.as_deref().is_some_and(|h| !h.is_empty()) {
            return Ok(Submitted::Accepted);
        }
        if is_unconfirmed_download_message(outcome.error.as_deref()) {
            return Ok(Submitted::Unconfirmed);
        }
        match ExistingTaskRejection::from_message(outcome.error.as_deref()) {
            Some(rejection) if rejection.is_target_specific() => {
                self.target_failures.insert(key);
            }
            _ => self.remember_failure(index),
        }
        Ok(Submitted::Rejected)
    }

    /// `_read_torrent`：读取真实文件集数；种子获取失败记瞬时冷却，磁力链只跳过当前阶段。
    async fn read_torrent(
        &mut self,
        index: usize,
        partial: bool,
    ) -> Option<(TorrentContent, BTreeSet<i64>)> {
        let context = &self.contexts[index];
        let torrent = context.torrent.clone()?;
        let title = torrent.title().unwrap_or_else(|| "None".to_owned());
        info!("读取种子文件以核对集数：{title} ...");
        let outcome = self.port.fetch_torrent(&torrent).await;
        let payload = match outcome.content {
            Some(TorrentContent::Bytes(bytes)) if !bytes.is_empty() => TorrentContent::Bytes(bytes),
            Some(TorrentContent::Magnet(text)) if !text.is_empty() => {
                let reason = if partial {
                    "无法解析"
                } else {
                    "无法确定"
                };
                warn!(
                    "{} 下载地址是磁力链，{reason}种子文件集数",
                    org_string(context)
                );
                return None;
            }
            _ => {
                if partial {
                    info!("{title} 种子下载失败！");
                } else {
                    warn!("{title} 种子下载失败！");
                }
                let error_msg = outcome
                    .failure
                    .unwrap_or_else(|| "下载种子内容为空".to_owned());
                let ttl = download_failure_ttl(Some(&error_msg), true);
                self.port
                    .record_failure(
                        context,
                        &error_msg,
                        self.options.downloader.as_deref(),
                        self.options.source.as_deref(),
                        ttl,
                    )
                    .await;
                self.remember_failure(index);
                if let Some(governance) = self.governance {
                    governance.report(
                        &self.contexts[index],
                        "failed",
                        Some("种子内容获取失败，未提交下载"),
                    );
                }
                return None;
            }
        };
        let episodes = torrent_episodes(
            self.port,
            context,
            &outcome.files,
            self.custom_words.as_deref(),
        );
        if partial {
            info!(
                "{} - {} 解析种子文件集数：{:?}",
                torrent.site_name().unwrap_or_else(|| "None".to_owned()),
                org_string(context),
                episodes
            );
        } else {
            info!("{} 解析种子文件集数为 {:?}", org_string(context), episodes);
        }
        Some((payload, episodes))
    }

    fn stopped(&self) -> bool {
        self.port.is_stopped()
    }

    // ---------------------------------------------------------------- 电影

    /// `_is_movie_blocked_by_pending`：刚确认转正或仍在待确认保护期的电影跳过替代版本。
    fn movie_blocked_by_pending(&self, index: usize, target_key: &str) -> bool {
        let context = &self.contexts[index];
        let title = torrent_title(context);
        let confirmed = !target_key.is_empty()
            && self.confirmed_pending.iter().any(|item| {
                !item.record.target_key.is_empty() && item.record.target_key == target_key
            });
        if confirmed {
            info!("{title} 跳过：该电影此前的待确认任务刚已在下载器中确认，本轮不提交其他版本");
            if let Some(governance) = self.governance {
                governance.report(
                    context,
                    "rejected",
                    Some("同一目标此前的待确认任务已在下载器确认，暂不提交其他版本"),
                );
            }
            return true;
        }
        let Some(record) = pending_blocks_movie(&self.pending_records, target_key) else {
            return false;
        };
        info!(
            "{title} 跳过：该电影已有已受理但尚未确认的任务（{}），本轮暂不提交其他版本",
            record.torrent_name.as_deref().unwrap_or("None")
        );
        if let Some(governance) = self.governance {
            governance.report(
                context,
                "rejected",
                Some("同一目标已有待确认下载任务，暂不提交其他版本"),
            );
        }
        true
    }

    /// `_download_movie_candidates`：电影成功后按身份去重，受理未确认时暂停同目标后续候选。
    async fn download_movies(&mut self) -> Result<(), SubmissionError> {
        let mut downloaded_keys: HashSet<String> = HashSet::new();
        let mut blocked_keys: HashSet<String> = HashSet::new();
        for index in 0..self.contexts.len() {
            if self.stopped() {
                break;
            }
            let context = &self.contexts[index];
            let (Some(media), Some(_)) = (context.media.as_ref(), context.torrent.as_ref()) else {
                continue;
            };
            if media.media_type() != Some(MediaType::Movie) {
                continue;
            }
            let download_key = media_title_year(media);
            if downloaded_keys.contains(&download_key) || blocked_keys.contains(&download_key) {
                continue;
            }
            let target_key = build_pending_target_key(Some(&record_media(media)));
            if self.movie_blocked_by_pending(index, &target_key) {
                blocked_keys.insert(download_key);
                continue;
            }
            let fingerprint = failure_fingerprint(context);
            if let Some(fp) = &fingerprint
                && let Some(failure) = self.failures.get(fp)
            {
                log_cooldown(context, failure.as_ref());
                continue;
            }
            info!("开始下载电影 {} ...", torrent_title(context));
            let args = self.submit_args(None, None);
            let outcome = self
                .port
                .download_single(&mut self.contexts[index], &args, self.governance)
                .await?;
            let title = torrent_title(&self.contexts[index]);
            if outcome.hash.as_deref().is_some_and(|h| !h.is_empty()) {
                info!("{title} 添加下载成功");
                self.downloaded.push(Downloaded::Candidate(index));
                downloaded_keys.insert(download_key);
            } else if is_unconfirmed_download_message(outcome.error.as_deref()) {
                warn!("{title} 已被下载器受理但暂未确认任务信息，本轮停止为该电影提交其他版本");
                blocked_keys.insert(download_key);
            } else if let Some(fp) = fingerprint {
                self.failures.insert(fp, None);
            }
        }
        Ok(())
    }

    // ---------------------------------------------------------------- 整季

    /// `_download_whole_seasons`：按候选优先级补缺失整季，成功提交后扣减缺季。
    async fn download_whole_seasons(&mut self) -> Result<(), SubmissionError> {
        info!("开始匹配电视剧整季：{:?}", self.no_exists);
        let mut needed: IndexMap<String, Vec<i64>> = IndexMap::new();
        for (media_key, seasons) in &self.no_exists {
            for info in seasons.values() {
                if info.episodes.is_empty() {
                    needed
                        .entry(media_key.clone())
                        .or_default()
                        .push(info.season.unwrap_or(1));
                }
            }
        }
        info!("缺失整季：{needed:?}");
        for (media_key, mut need_seasons) in needed {
            for index in 0..self.contexts.len() {
                if self.stopped() {
                    break;
                }
                let seasons = self.whole_season_candidate(index, &media_key, &need_seasons);
                if seasons.is_empty()
                    || !self
                        .submit_whole_season(index, &media_key, &seasons)
                        .await?
                {
                    continue;
                }
                need_seasons = update_no_exists_seasons(
                    &mut self.no_exists,
                    &media_key,
                    &need_seasons,
                    &seasons,
                );
                info!("{media_key} 剩余需要季：{need_seasons:?}");
                if need_seasons.is_empty() {
                    break;
                }
            }
        }
        Ok(())
    }

    /// `_whole_season_candidate`：身份、季范围及完整覆盖要求都满足的整季候选。
    fn whole_season_candidate(&self, index: usize, media_key: &str, needed: &[i64]) -> Vec<i64> {
        let context = &self.contexts[index];
        let (Some(_), Some(meta)) = (context.media.as_ref(), context.meta.as_ref()) else {
            return Vec::new();
        };
        if !is_tv(context) {
            return Vec::new();
        }
        let mut seasons = meta.season_list();
        if seasons.is_empty() {
            seasons = vec![1];
        }
        if !matches_media_identity(context, media_key) {
            return Vec::new();
        }
        if self.is_downloaded(index) || self.in_failure_cooldown(index) {
            return Vec::new();
        }
        if !seasons.iter().all(|season| needed.contains(season)) {
            return Vec::new();
        }
        if seasons.iter().any(|season| {
            self.unconfirmed_seasons
                .contains(&(media_key.to_owned(), *season))
                || !self.unconfirmed_episodes_for(media_key, *season).is_empty()
        }) {
            return Vec::new();
        }
        let required = get_required_episodes(&self.no_exists, media_key, seasons[0]);
        // 标注集数的单季包只在完整覆盖目标范围时与无集数整季包同轮按优先级竞争；
        // 未知总集数或部分范围仍交给后续阶段。
        let labelled: BTreeSet<i64> = meta.episode_list().into_iter().collect();
        if !labelled.is_empty()
            && (seasons.len() != 1 || required.is_empty() || !required.is_subset(&labelled))
        {
            return Vec::new();
        }
        if !allows_full_season(&seasons, &required, context) {
            return Vec::new();
        }
        seasons
    }

    /// `_inspect_whole_season`：按种子真实文件写入离散集号，返回内容、是否完整覆盖与提交选集。
    async fn inspect_whole_season(
        &mut self,
        index: usize,
        media_key: &str,
        season: i64,
    ) -> Option<(TorrentContent, bool, Option<BTreeSet<i64>>)> {
        let (content, episodes) = self.read_torrent(index, false).await?;
        if episodes.is_empty() || !allows_full_pack(&episodes, &self.contexts[index]) {
            return None;
        }
        let list: Vec<i64> = episodes.iter().copied().collect();
        if let Some(meta) = self.contexts[index].meta.as_mut() {
            meta.set_episode_list(&list);
        }
        let org = org_string(&self.contexts[index]);
        let info = get_no_exist_media(&self.no_exists, media_key, season);
        let required = if requires_complete_coverage(info) {
            get_required_episodes(&self.no_exists, media_key, season)
        } else {
            BTreeSet::new()
        };
        let total = get_season_episodes(&self.no_exists, media_key, season);
        let complete = !required.is_empty() && required.is_subset(&episodes);
        if complete {
            let required: Vec<i64> = required.iter().copied().collect();
            info!(
                "{org} 解析文件集数已完整覆盖目标范围：{}",
                format_ranges(&required)
            );
        }
        if !required.is_empty() && !complete {
            let missing: Vec<i64> = required.difference(&episodes).copied().collect();
            info!(
                "{org} 解析文件集数未覆盖目标范围，缺少 {}，先放弃这个种子",
                format_ranges(&missing)
            );
            return None;
        }
        if required.is_empty()
            && total != 0
            && i64::try_from(episodes.len()).unwrap_or(i64::MAX) < total
        {
            info!("{org} 解析文件集数发现不是完整合集，先放弃这个种子");
            return None;
        }
        // 完整覆盖范围来自订阅起止集；整包超出范围时只选目标集，不下载订阅外的剧集。
        let selected = (complete && required != episodes).then_some(required);
        if let Some(selected) = &selected {
            let items: Vec<i64> = selected.iter().copied().collect();
            info!(
                "{org} 种子包含目标范围外的剧集，仅选择：{}",
                format_ranges(&items)
            );
        }
        Some((content, complete, selected))
    }

    /// `_submit_whole_season`：单季核对真实文件后提交，多季整包提交；成功后记入已下载。
    async fn submit_whole_season(
        &mut self,
        index: usize,
        media_key: &str,
        seasons: &[i64],
    ) -> Result<bool, SubmissionError> {
        let mut complete = false;
        let outcome = if seasons.len() == 1 {
            let Some((content, is_complete, selected)) = self
                .inspect_whole_season(index, media_key, seasons[0])
                .await
            else {
                return Ok(false);
            };
            complete = is_complete;
            info!("开始下载 {} ...", torrent_title(&self.contexts[index]));
            self.submit(index, Some(content), selected).await?
        } else {
            info!("开始下载 {} ...", torrent_title(&self.contexts[index]));
            self.submit(index, None, None).await?
        };
        let title = torrent_title(&self.contexts[index]);
        match outcome {
            Submitted::Unconfirmed => {
                for season in seasons {
                    self.unconfirmed_seasons
                        .insert((media_key.to_owned(), *season));
                }
                warn!(
                    "{title} 已被下载器受理但暂未确认任务信息，本轮停止为 {media_key} 季 {seasons:?} 提交其他版本"
                );
                Ok(false)
            }
            Submitted::Rejected => Ok(false),
            Submitted::Accepted => {
                if complete {
                    self.contexts[index].confirmed_full_coverage = true;
                }
                info!("{title} 添加下载成功");
                self.downloaded.push(Downloaded::Candidate(index));
                Ok(true)
            }
        }
    }

    // ---------------------------------------------------------------- 完整集

    /// `_download_episode_packs`：按阶段开始时的季快照遍历完整集包。
    async fn download_episode_packs(&mut self) -> Result<(), SubmissionError> {
        info!("开始电视剧完整集匹配：{:?}", self.no_exists);
        let media_keys: Vec<String> = self.no_exists.keys().cloned().collect();
        for media_key in media_keys {
            let Some(seasons) = self.no_exists.get(&media_key).filter(|s| !s.is_empty()) else {
                continue;
            };
            // 单季成功会重写缺集字典；每个媒体仍按阶段开始时的季快照遍历。
            let snapshot: Vec<(i64, NotExistMediaInfo)> =
                seasons.iter().map(|(s, i)| (*s, i.clone())).collect();
            for (season, info) in snapshot {
                self.download_season_episode_packs(&media_key, season, &info)
                    .await?;
            }
        }
        Ok(())
    }

    /// `_download_season_episode_packs`：提交能完整匹配缺集的包，逐次更新该季剩余缺集。
    async fn download_season_episode_packs(
        &mut self,
        media_key: &str,
        season: i64,
        info: &NotExistMediaInfo,
    ) -> Result<(), SubmissionError> {
        let mut needed = info.needed_episodes();
        for index in 0..self.contexts.len() {
            if self.stopped() {
                break;
            }
            let episodes = self.episode_pack_candidate(index, media_key, season, &needed, info);
            if episodes.is_empty() {
                continue;
            }
            let title = self.contexts[index]
                .meta
                .as_ref()
                .map(mp_meta::MetaInfo::name)
                .unwrap_or_default();
            info!("开始下载 {title} ...");
            match self.submit(index, None, Some(episodes.clone())).await? {
                Submitted::Unconfirmed => {
                    for episode in &episodes {
                        self.unconfirmed_episodes
                            .insert((media_key.to_owned(), season, *episode));
                    }
                    warn!(
                        "{title} 已被下载器受理但暂未确认任务信息，本轮停止为 {media_key} 季 {season} 集 {:?} 提交其他版本",
                        episodes.iter().collect::<Vec<_>>()
                    );
                    continue;
                }
                Submitted::Rejected => continue,
                Submitted::Accepted => {}
            }
            if requires_complete_coverage(Some(info)) {
                self.contexts[index].confirmed_full_coverage = true;
            }
            info!("{title} 添加下载成功");
            self.downloaded.push(Downloaded::Candidate(index));
            needed = update_no_exists_episodes(
                &mut self.no_exists,
                media_key,
                season,
                &needed,
                &episodes,
            );
            info!("季 {season} 剩余需要集：{needed:?}");
        }
        Ok(())
    }

    /// `_episode_pack_candidate`：区分完整覆盖与普通补集，返回符合集数限制的待提交集号。
    fn episode_pack_candidate(
        &self,
        index: usize,
        media_key: &str,
        season: i64,
        needed: &[i64],
        info: &NotExistMediaInfo,
    ) -> BTreeSet<i64> {
        let context = &self.contexts[index];
        let (Some(_), Some(meta)) = (context.media.as_ref(), context.meta.as_ref()) else {
            return BTreeSet::new();
        };
        if !is_tv(context) || !matches_media_identity(context, media_key) {
            return BTreeSet::new();
        }
        if self.is_downloaded(index) || self.in_failure_cooldown(index) {
            return BTreeSet::new();
        }
        if meta.season_list() != [season] {
            return BTreeSet::new();
        }
        if self
            .unconfirmed_seasons
            .contains(&(media_key.to_owned(), season))
        {
            return BTreeSet::new();
        }
        let episodes: BTreeSet<i64> = meta.episode_list().into_iter().collect();
        if episodes.is_empty() {
            return BTreeSet::new();
        }
        let blocked = self.unconfirmed_episodes_for(media_key, season);
        let needed: BTreeSet<i64> = needed.iter().copied().collect();
        let effective: BTreeSet<i64> = apply_allowed_episodes(&needed, context)
            .difference(&blocked)
            .copied()
            .collect();
        if effective.is_empty() {
            return BTreeSet::new();
        }
        if requires_complete_coverage(Some(info)) {
            let required = get_required_episodes(&self.no_exists, media_key, season);
            if !required.is_disjoint(&blocked) {
                return BTreeSet::new();
            }
            let matches = !required.is_empty()
                && required.is_subset(&episodes)
                && allows_full_pack(&episodes, context);
            return if matches { required } else { BTreeSet::new() };
        }
        if episodes.is_subset(&effective) {
            episodes
        } else {
            BTreeSet::new()
        }
    }

    // ---------------------------------------------------------------- 拆包

    /// `_download_partial_packs`：只为允许部分补集且仍有明确缺集的季进入拆包阶段。
    async fn download_partial_packs(&mut self) -> Result<(), SubmissionError> {
        info!("开始电视剧多集拆包匹配：{:?}", self.no_exists);
        let media_keys: Vec<String> = self.no_exists.keys().cloned().collect();
        for media_key in media_keys {
            let Some(seasons) = self.no_exists.get(&media_key).filter(|s| !s.is_empty()) else {
                continue;
            };
            let season_keys: Vec<i64> = seasons.keys().copied().collect();
            for season in season_keys {
                let Some(info) = get_no_exist_media(&self.no_exists, &media_key, season) else {
                    continue;
                };
                if info.require_complete_coverage || info.episodes.is_empty() {
                    continue;
                }
                let needed = info.episodes.clone();
                self.download_season_partial_packs(&media_key, season, needed)
                    .await?;
            }
        }
        Ok(())
    }

    /// `_download_season_partial_packs`：按优先级解析多集包，只扣减成功提交的选中集号。
    async fn download_season_partial_packs(
        &mut self,
        media_key: &str,
        season: i64,
        mut needed: Vec<i64>,
    ) -> Result<(), SubmissionError> {
        if self
            .unconfirmed_seasons
            .contains(&(media_key.to_owned(), season))
        {
            return Ok(());
        }
        for index in 0..self.contexts.len() {
            if self.stopped() {
                break;
            }
            let context = &self.contexts[index];
            if context.media.is_none() || context.meta.is_none() || !is_tv(context) {
                continue;
            }
            // 拆包阶段沿用先检查重复与冷却、再检查缺集与媒体身份的顺序。
            if self.is_downloaded(index) || self.in_failure_cooldown(index) {
                continue;
            }
            if needed.is_empty() {
                break;
            }
            let blocked = self.unconfirmed_episodes_for(media_key, season);
            let needed_set: BTreeSet<i64> = needed.iter().copied().collect();
            let effective: BTreeSet<i64> = apply_allowed_episodes(&needed_set, context)
                .difference(&blocked)
                .copied()
                .collect();
            if effective.is_empty()
                || !self.matches_partial_pack(index, media_key, season, &effective)
            {
                continue;
            }
            let selected = self
                .submit_partial_pack(index, &effective, media_key, season)
                .await?;
            if !selected.is_empty() {
                needed = update_no_exists_episodes(
                    &mut self.no_exists,
                    media_key,
                    season,
                    &needed,
                    &selected,
                );
                info!("季 {season} 剩余需要集：{needed:?}");
            }
        }
        Ok(())
    }

    /// `_matches_partial_pack`：按媒体身份和单季范围预筛拆包候选。
    fn matches_partial_pack(
        &self,
        index: usize,
        media_key: &str,
        season: i64,
        effective: &BTreeSet<i64>,
    ) -> bool {
        let context = &self.contexts[index];
        let Some(meta) = context.meta.as_ref() else {
            return false;
        };
        let labelled = meta.episode_list();
        matches_media_identity(context, media_key)
            && (labelled.is_empty() || labelled.iter().any(|e| effective.contains(e)))
            && meta.season_list() == [season]
    }

    /// `_submit_partial_pack`：只在成功提交选中文件后更新识别集数。
    async fn submit_partial_pack(
        &mut self,
        index: usize,
        effective: &BTreeSet<i64>,
        media_key: &str,
        season: i64,
    ) -> Result<BTreeSet<i64>, SubmissionError> {
        let Some((content, episodes)) = self.read_torrent(index, true).await else {
            return Ok(BTreeSet::new());
        };
        let (site_name, title) = {
            let torrent = self.contexts[index].torrent.as_ref();
            (
                torrent
                    .and_then(crate::submission::TorrentInfo::site_name)
                    .unwrap_or_else(|| "None".to_owned()),
                torrent_title(&self.contexts[index]),
            )
        };
        let selected: BTreeSet<i64> = episodes.intersection(effective).copied().collect();
        if selected.is_empty() {
            info!("{site_name} - {title} 没有需要的集，跳过...");
            return Ok(BTreeSet::new());
        }
        info!("{site_name} - {title} 选中集数：{}", set_display(&selected));
        info!("开始下载 {title} ...");
        match self
            .submit(index, Some(content), Some(selected.clone()))
            .await?
        {
            Submitted::Unconfirmed => {
                for episode in &selected {
                    self.unconfirmed_episodes
                        .insert((media_key.to_owned(), season, *episode));
                }
                warn!(
                    "{title} 已被下载器受理但暂未确认任务信息，本轮停止为 {media_key} 季 {season} 集 {:?} 提交其他版本",
                    selected.iter().collect::<Vec<_>>()
                );
                return Ok(BTreeSet::new());
            }
            Submitted::Rejected => return Ok(BTreeSet::new()),
            Submitted::Accepted => {}
        }
        info!("{title} 添加下载成功");
        self.downloaded.push(Downloaded::Candidate(index));
        // 保留种子内真实文件集号，避免断档被连续区间吞掉。
        let list: Vec<i64> = episodes.iter().copied().collect();
        if let Some(meta) = self.contexts[index].meta.as_mut() {
            meta.set_episode_list(&list);
        }
        Ok(selected)
    }
}
