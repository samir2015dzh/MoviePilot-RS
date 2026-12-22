//! 单条订阅的一轮搜索：确定缺集、逐页搜索、提交与收尾对账（Python `_process_search_subscription` 与
//! `_process_paged_subscription`）。
//!
//! 与 Python 的差异：
//!
//! - 搜索计划使用总集数修正后的订阅，Python 仍用修正前的快照；
//! - 收尾时识别结果与订阅不符按缺集未知处理，不结算完成；
//! - 停止时没有任何下载的一批候选不记为已处理，恢复后重新提交。

use std::sync::{Arc, PoisonError};

use mp_download::batch::NoExists;
use mp_download::records::pending::{
    MissingSeason, build_pending_target_key, pending_blocks_movie, pending_targets_for_scan,
};
use mp_download::submission::DownloadContext;
use mp_download::submission::context::{media_text, record_media};
use mp_filter::ExtraFilterParams;
use mp_media::text::truthy;
use mp_meta::{MediaType, MetaInfo};
use mp_recognize::MediaInfo;
use mp_search::chain::SearchChain;
use mp_search::collection::Targets;
use mp_search::plan::MediaSearchPlan;
use mp_search::ports::SiteBudget;
use mp_search::sources::search_targets;
use mp_subscribe::SubscribeError;
use mp_subscribe::chain::SubscribeChain;
use mp_subscribe::completion::CompletionCheck;
use mp_subscribe::lookup::BoxFuture;
use mp_subscribe::metadata::FreshFacts;
use mp_subscribe::model::SubscriptionSnapshot;
use mp_subscribe::policy::{CandidateRequest, candidate_contract_changed, source_keyword};
use mp_subscribe::priority::{build_full_pack_first_no_exists, subscribe_media_key};
use mp_subscribe::round::ActivityRun;
use mp_subscribe::selection::SubscribeDefaults;
use mp_subscribe::service::{SubscriptionActor, UpdateOutcome};
use mp_subscribe_queue::session::SessionSnapshot;
use mp_subscribe_queue::time;
use serde_json::{Map, Value, json};

use crate::error::SearchOutcome;
use crate::execution::{Execution, Submission, record};
use crate::filter::{CandidateRules, EpisodeRules, is_set};
use crate::scan::{Cooldowns, ScanOptions, ScanRun, SearchScan};
use mp_subscribe::redact;

/// 单调时钟，返回秒数。
pub type Monotonic = Arc<dyn Fn() -> f64 + Send + Sync>;

/// 一条订阅本轮搜索的部件。
pub(crate) struct Round<'a> {
    pub chain: &'a SubscribeChain,
    /// 已接上站点预算与活动的搜索链
    pub search: SearchChain,
    pub budget: Arc<dyn SiteBudget>,
    pub execution: &'a Execution,
    pub run: Arc<ActivityRun>,
    pub monotonic: Monotonic,
}

/// 已确定的搜索目标。
struct Target {
    subscribe: SubscriptionSnapshot,
    meta: MetaInfo,
    media: MediaInfo,
    missing: NoExists,
    media_key: String,
}

impl Target {
    fn is_movie(&self) -> bool {
        self.media.media_type() == Some(MediaType::Movie)
    }

    fn plan(&self, no_exists: NoExists) -> MediaSearchPlan {
        MediaSearchPlan {
            media: self.media.clone(),
            keyword: None,
            no_exists: Some(no_exists),
            sites: Vec::new(),
            rule_groups: None,
            by_imdb_id: false,
            custom_words: Vec::new(),
            filter_params: ExtraFilterParams::default(),
            candidate_filter: None,
        }
    }
}

/// 修改订阅字段；订阅已删除时沿用原快照。
pub(crate) async fn update_fields(
    chain: &SubscribeChain,
    subscribe: SubscriptionSnapshot,
    scene: &str,
    fields: Map<String, Value>,
) -> SearchOutcome<SubscriptionSnapshot> {
    let actor = SubscriptionActor {
        name: "chain".to_owned(),
        is_superuser: true,
    };
    let outcome = chain
        .service
        .update(subscribe.id, &actor, scene, |_| Ok::<_, ()>(fields))
        .await?;
    Ok(match outcome {
        UpdateOutcome::Updated(change) => change.snapshot,
        UpdateOutcome::Missing | UpdateOutcome::Rejected(()) => subscribe,
    })
}

/// 附加参数中影响候选的全部条件，写入检查点签名（Python `get_params` 的完整返回值）。
fn filter_signature(
    subscribe: &SubscriptionSnapshot,
    defaults: &SubscribeDefaults,
    params: &ExtraFilterParams,
) -> Value {
    let own = |own: &Option<String>, name: &str| match own {
        Some(text) if !text.is_empty() => Value::from(text.clone()),
        _ => defaults.params.get(name).cloned().unwrap_or_default(),
    };
    let mut values = Map::new();
    values.insert("include".into(), own(&subscribe.include, "include"));
    values.insert("exclude".into(), own(&subscribe.exclude, "exclude"));
    values.insert("quality".into(), json!(params.quality));
    values.insert("resolution".into(), json!(params.resolution));
    values.insert("effect".into(), json!(params.effect));
    for name in ["tv_size", "movie_size", "min_seeders", "min_seeders_time"] {
        let value = defaults.params.get(name).cloned().unwrap_or_default();
        values.insert(name.into(), value);
    }
    values.retain(|_, value| !value.is_null());
    Value::Object(values)
}

/// 洗版本轮覆盖的目标集。
fn best_version_targets(target: &Target) -> std::collections::BTreeSet<i64> {
    let subscribe = &target.subscribe;
    let missing = subscribe
        .season
        .and_then(|season| target.missing.get(&target.media_key)?.get(&season))
        .filter(|info| !info.episodes.is_empty());
    if let Some(info) = missing {
        return info.episodes.iter().copied().collect();
    }
    let start = subscribe.start_episode.filter(|start| *start != 0);
    (start.unwrap_or(1)..=subscribe.total_episode.unwrap_or(0)).collect()
}

impl Round<'_> {
    /// 搜索一条订阅，返回处理后的订阅；`None` 表示它已完成或被删除。
    pub(crate) async fn process(
        &self,
        subscribe: SubscriptionSnapshot,
    ) -> SearchOutcome<Option<SubscriptionSnapshot>> {
        tracing::info!(scope_only = true, "开始搜索订阅：{}", subscribe.name);
        let result = Box::pin(self.search(subscribe)).await?;
        if result.is_some() {
            tracing::info!(scope_only = true, "本轮搜索结束，订阅继续等待");
        } else {
            tracing::info!(
                scope_only = true,
                "本轮搜索结束，订阅状态已更新；请以完成记录为准"
            );
        }
        Ok(result)
    }

    async fn search(
        &self,
        mut subscribe: SubscriptionSnapshot,
    ) -> SearchOutcome<Option<SubscriptionSnapshot>> {
        self.execution.ensure_active().await?;
        // 站点补查属于同一轮搜索，不能反复推迟下一轮的完整检查
        if self.execution.task().pending_site_ids.is_none() {
            let now = time::text(self.search.deps().clock.now());
            let fields = Map::from_iter([("last_search".to_owned(), Value::from(now))]);
            subscribe = update_fields(self.chain, subscribe, "search", fields).await?;
        }
        tracing::debug!("开始搜索订阅，标题：{} ...", subscribe.name);
        let Some(target) = self.prepare(&subscribe).await? else {
            return Ok(Some(subscribe));
        };
        self.execution.report_phase("searching", None).await;
        self.process_pages(target).await
    }

    /// 识别订阅目标并计算缺集；识别不到、缺集未知或已齐时为 `None`。
    async fn prepare(&self, subscribe: &SubscriptionSnapshot) -> SearchOutcome<Option<Target>> {
        let mut facts = FreshFacts::default();
        let found = self
            .chain
            .identify_target(subscribe, &mut facts, "搜索")
            .await?;
        let Some(found) = found else {
            return Ok(None);
        };
        self.execution.ensure_active().await?;
        let key = subscribe_media_key(subscribe);
        let checked = self
            .chain
            .check_and_handle_existing_media(subscribe, &found.meta, &found.media, key.as_deref())
            .await;
        let checked = match checked {
            Ok(checked) => checked,
            Err(error) if error.is_unknown() => {
                tracing::warn!(
                    "订阅《{}》媒体库查询失败，本轮跳过搜索：{}",
                    subscribe.name,
                    redact(&error.to_string())
                );
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        Ok((!checked.satisfied).then(|| Target {
            subscribe: checked.subscribe,
            meta: found.meta,
            media: found.media,
            missing: checked.no_exists,
            media_key: key.unwrap_or_default(),
        }))
    }

    async fn process_pages(
        &self,
        mut target: Target,
    ) -> SearchOutcome<Option<SubscriptionSnapshot>> {
        let id = target.subscribe.id;
        let target_key = build_pending_target_key(Some(&record_media(&target.media)));
        let pending = self
            .chain
            .reconcile_pending_downloads(None, Some(id))
            .await?;
        if !pending.confirmed.is_empty() {
            match self.chain.current(id).await? {
                Some(current) => target.subscribe = current,
                None => return Ok(None),
            }
        }
        if target.is_movie() && pending_blocks_movie(&pending.still_pending, &target_key).is_some()
        {
            tracing::info!(
                "订阅 {} 存在已受理但尚未确认的下载任务，本轮跳过搜索避免重复提交其他版本",
                target.subscribe.name
            );
            self.execution
                .update_progress(|progress| progress.scan_finished = true);
            self.execution.report_phase("finished", None).await;
            return Ok(self.chain.current(id).await?);
        }
        let defaults = self.chain.defaults().await?;
        let (plan, options, episodes) = self.plan(&target, &defaults).await?;
        let session = self.execution.load_session().await?;
        let started = (self.monotonic)();
        let run = PagedRun {
            round: self,
            target: &target,
            target_key,
            rules: CandidateRules {
                chain: self.chain,
                search: &self.search,
                subscribe: &target.subscribe,
                run: &self.run,
                stop: &self.search.deps().stop,
                episodes,
            },
            session: std::sync::Mutex::new(session.clone()),
            started,
        };
        let payload = session.as_ref().map(|session| session.payload.as_str());
        let mut scan = SearchScan::new(&run, self.search.clone(), plan, options, payload).await?;
        self.execution
            .update_progress(|progress| progress.incremental = true);
        scan.run().await?;
        if !self.execution.should_stop().await? {
            self.settle(&target).await?;
        }
        let finished = !self.execution.should_stop().await?;
        self.execution
            .update_progress(|progress| progress.scan_finished = finished);
        let cooling = scan.cooldown_text();
        self.execution
            .set_result_message((!cooling.is_empty()).then_some(cooling));
        self.execution.report_phase("finished", None).await;
        Ok(self.chain.current(id).await?)
    }

    /// 搜索计划与策略；电视剧洗版的规则组按候选覆盖的集选择，不放进计划。
    async fn plan(
        &self,
        target: &Target,
        defaults: &SubscribeDefaults,
    ) -> SearchOutcome<(MediaSearchPlan, ScanOptions, Option<EpisodeRules>)> {
        let subscribe = &target.subscribe;
        let best_version = is_set(subscribe.best_version);
        let mut rule_groups = defaults.rule_groups(subscribe);
        let mut rules = None;
        let mut episodes = None;
        if best_version && target.media.media_type() == Some(MediaType::Tv) {
            let (normal, best) = if truthy(subscribe.filter_groups.as_ref()) {
                (rule_groups.clone(), rule_groups)
            } else {
                (defaults.rule_groups.clone(), rule_groups)
            };
            rule_groups = Vec::new();
            rules = Some(json!({"normal": normal, "best": best}));
            episodes = Some(EpisodeRules {
                normal,
                best,
                targets: best_version_targets(target),
            });
        }
        let filter_params = defaults.filter_params(subscribe);
        let words = subscribe.custom_words.as_deref().unwrap_or_default();
        let custom_words = if words.is_empty() {
            Vec::new()
        } else {
            words.split('\n').map(str::to_owned).collect()
        };
        let config = &self.search.deps().config;
        let strategy = config.get("SubscribeSearchStrategy").await;
        let strategy = strategy.map_err(SubscribeError::Config)?;
        let strategy = if best_version {
            "full"
        } else {
            strategy.as_str().unwrap_or("smart")
        };
        let prefer_pack =
            build_full_pack_first_no_exists(subscribe, &target.media_key, Some(&target.missing))
                .is_some();
        let options = ScanOptions {
            full: strategy == "full" || prefer_pack,
            complete_scan: Some(strategy == "full"),
            page_limit: (strategy == "single_page").then_some(1),
            prefer_complete: prefer_pack,
            target_scope: Some((
                subscribe.start_episode.filter(|v| *v != 0).unwrap_or(1),
                subscribe.total_episode.unwrap_or(0),
            )),
            rules,
            filter: filter_signature(subscribe, defaults, &filter_params),
        };
        let has_imdb_id = media_text(&target.media, "imdb_id").is_some_and(|id| !id.is_empty());
        let plan = MediaSearchPlan {
            keyword: subscribe.keyword.clone(),
            sites: defaults.subscription_sites(subscribe),
            rule_groups: Some(rule_groups),
            by_imdb_id: is_set(subscribe.search_imdbid) && has_imdb_id,
            custom_words,
            filter_params,
            ..target.plan(target.missing.clone())
        };
        Ok((plan, options, episodes))
    }

    /// 按当前订阅对账缺集并判断是否完成；缺集未知、订阅已删除或条件已变化时不结算。
    async fn settle(&self, target: &Target) -> SearchOutcome<()> {
        let Some(current) = self.chain.current(target.subscribe.id).await? else {
            return Ok(());
        };
        if candidate_contract_changed(&target.subscribe, &current) {
            return Ok(());
        }
        let missing = self
            .chain
            .resolve_confirmed_missing(
                &current,
                &target.meta,
                &target.media,
                Some(&target.media_key),
            )
            .await;
        let (satisfied, missing) = match missing {
            Ok(missing) => missing,
            Err(error) if error.is_unknown() => {
                tracing::warn!(
                    "订阅《{}》媒体库查询失败，本轮不结算完成状态：{}",
                    current.name,
                    redact(&error.to_string())
                );
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        };
        self.finish(CompletionCheck {
            subscribe: &current,
            meta: &target.meta,
            media: &target.media,
            downloads: &[],
            lefts: Some(&missing),
            force: satisfied,
        })
        .await
    }

    /// 完成判定；订阅已由其他流程完成时不算错误。
    async fn finish(&self, check: CompletionCheck<'_>) -> SearchOutcome<()> {
        match self.chain.finish_subscribe_or_not(check).await {
            Ok(_) => Ok(()),
            Err(SubscribeError::CompletionConflict(id)) => {
                tracing::info!("订阅 {id} 已由其他流程完成，本轮不再结算");
                Ok(())
            }
            Err(error) => Err(error.into()),
        }
    }
}

/// 逐页搜索的宿主。
struct PagedRun<'a> {
    round: &'a Round<'a>,
    target: &'a Target,
    target_key: String,
    rules: CandidateRules<'a>,
    session: std::sync::Mutex<Option<SessionSnapshot>>,
    started: f64,
}

impl PagedRun<'_> {
    fn session(&self) -> Option<SessionSnapshot> {
        let session = self.session.lock();
        session.unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn set_session(&self, session: Option<SessionSnapshot>) {
        *self.session.lock().unwrap_or_else(PoisonError::into_inner) = session;
    }

    /// 本批中已受理但尚未确认的目标，不再为它们翻页。
    async fn pending(&self, goals: &Targets) -> Targets {
        let Some(downloads) = &self.round.chain.downloads else {
            return Targets::new();
        };
        if self.target_key.is_empty() {
            return Targets::new();
        }
        let records = downloads
            .list_pending(std::slice::from_ref(&self.target_key))
            .await;
        let seasons: Vec<(i64, MissingSeason)> = self
            .target
            .missing
            .get(&self.target.media_key)
            .into_iter()
            .flatten()
            .map(|(season, info)| {
                let missing = MissingSeason {
                    episodes: info.episodes.clone(),
                    total_episode: info.total_episode.unwrap_or(0),
                    start_episode: info.start_episode,
                };
                (*season, missing)
            })
            .collect();
        let kind = self.target.media.media_type();
        pending_targets_for_scan(&records, &self.target_key, kind, &seasons)
            .intersection(goals)
            .cloned()
            .collect()
    }

    async fn submit_batch(
        &self,
        contexts: Vec<DownloadContext>,
        goals: &Targets,
    ) -> SearchOutcome<Targets> {
        let round = self.round;
        let (execution, target) = (round.execution, self.target);
        execution.ensure_active().await?;
        execution.report_phase("preparing", None).await;
        tracing::info!(
            scope_only = true,
            "本页可选资源 {} 个，开始检查下载条件",
            contexts.len()
        );
        let governance = Submission::new(execution, &round.run, &target.subscribe);
        let outcome = round
            .chain
            .submit_candidates(CandidateRequest {
                subscribe: &target.subscribe,
                contexts,
                no_exists: target.missing.clone(),
                media_key: &target.media_key,
                allow_paused: execution.allow_paused(),
                eligible_targets: Some(goals),
                observer: Some(&governance),
            })
            .await?;
        for download in &outcome.downloads {
            record(&round.run, download, "submitted", None);
        }
        tracing::info!(
            scope_only = true,
            "本页新增下载 {} 个",
            outcome.downloads.len()
        );
        if outcome.downloads.is_empty() {
            // 因停止而没有提交的候选留给恢复后处理
            execution.ensure_active().await?;
        }
        let mut settled = if target.is_movie() {
            if outcome.downloads.is_empty() {
                Targets::new()
            } else {
                goals.clone()
            }
        } else if outcome.no_exists.is_empty() {
            goals.clone()
        } else {
            let left = search_targets(&target.plan(outcome.no_exists.clone()));
            goals.difference(&left).cloned().collect()
        };
        settled.extend(self.pending(goals).await);
        if !outcome.downloads.is_empty()
            && round.chain.current(target.subscribe.id).await?.is_some()
        {
            round
                .finish(CompletionCheck {
                    subscribe: &outcome.subscribe,
                    meta: &target.meta,
                    media: &target.media,
                    downloads: &outcome.downloads,
                    lefts: Some(&outcome.no_exists),
                    force: false,
                })
                .await?;
        }
        Ok(settled)
    }
}

impl ScanRun for PagedRun<'_> {
    fn stopping(&self) -> BoxFuture<'_, SearchOutcome<bool>> {
        Box::pin(self.round.execution.should_stop())
    }

    fn halted(&self) -> BoxFuture<'_, ()> {
        Box::pin(self.round.execution.halted())
    }

    fn budget(&self) -> Option<&Arc<dyn SiteBudget>> {
        Some(&self.round.budget)
    }

    fn elapsed(&self) -> f64 {
        (self.round.monotonic)() - self.started
    }

    fn save<'a>(&'a self, payload: &'a str) -> BoxFuture<'a, SearchOutcome<()>> {
        Box::pin(async move {
            let current = self.session();
            let saved = self
                .round
                .execution
                .save_session(current.as_ref(), payload)
                .await?;
            self.set_session(Some(saved));
            Ok(())
        })
    }

    fn clear(&self) -> BoxFuture<'_, SearchOutcome<()>> {
        Box::pin(async move {
            if let Some(current) = self.session() {
                self.round.execution.clear_session(&current).await?;
                self.set_session(None);
            }
            Ok(())
        })
    }

    fn filter(
        &self,
        contexts: Vec<DownloadContext>,
    ) -> BoxFuture<'_, SearchOutcome<Vec<DownloadContext>>> {
        Box::pin(self.rules.apply(contexts))
    }

    fn submit<'a>(
        &'a self,
        contexts: Vec<DownloadContext>,
        goals: &'a Targets,
    ) -> BoxFuture<'a, SearchOutcome<Targets>> {
        Box::pin(self.submit_batch(contexts, goals))
    }

    fn cooldowns<'a>(
        &'a self,
        contexts: &'a [DownloadContext],
    ) -> BoxFuture<'a, SearchOutcome<Cooldowns>> {
        Box::pin(async move {
            let Some(downloads) = &self.round.chain.downloads else {
                return Ok(Cooldowns::new());
            };
            let subscribe = &self.target.subscribe;
            let source = source_keyword(subscribe);
            let downloader = subscribe.downloader.as_deref();
            Ok(downloads.cooldowns(contexts, &source, downloader).await)
        })
    }
}
