//! 与 `scripts/export_search_contract.py` 相同的替身：按场景应答并记录调用。

#![allow(dead_code)]

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use jiff::Timestamp;
use jiff::tz::TimeZone;
use mp_download::submission::{DownloadContext, TorrentInfo};
use mp_filter::ExtraFilterParams;
use mp_meta::{MediaType, MetaInfo, ParseOptions};
use mp_recognize::MediaInfo;
use mp_search::ports::{
    AcquireError, BudgetClaim, BudgetUnavailable, Clock, MediaRecognizer, Observation,
    PluginResources, SearchActivity, SearchConfig, SearchProgress, SearchSites, SiteActivity,
    SiteBudget, SiteUpload, WaitReason,
};
use mp_search::rules::RuleRejection;
use mp_search::{MediaSearchPlan, SearchChain, SearchDeps, SearchSettings};
use mp_site_access::{SearchOutcome, SearchReport};
use mp_torrent::helper::Sleeper;
use mp_torrent::transport::BoxFuture;
use serde_json::{Map, Value, json};

/// 读取契约文件。
pub fn contract(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/search")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// Python 的 `MetaBase.to_dict` 省略从未赋值的属性，Rust 固定输出全部字段（空值），见 `contracts/search` 的说明。
fn unset_meta(want: &Map<String, Value>, got: &Value) -> bool {
    want.contains_key("apply_words")
        && (got.is_null()
            || *got == false
            || *got == json!([])
            || *got == json!(0)
            || *got == json!(""))
}

/// 数值按大小比较，其余逐项相等；返回第一处差异的位置。
pub fn difference(want: &Value, got: &Value) -> Option<String> {
    match (want, got) {
        (Value::Number(a), Value::Number(b)) => {
            let (a, b) = (a.as_f64().unwrap(), b.as_f64().unwrap());
            ((a - b).abs() > 1e-9 * a.abs().max(1.0)).then(|| format!(" 期望 {a}，实际 {b}"))
        }
        (Value::Array(a), Value::Array(b)) if a.len() == b.len() => a
            .iter()
            .zip(b)
            .enumerate()
            .find_map(|(at, (a, b))| Some(format!("[{at}]{}", difference(a, b)?))),
        (Value::Object(a), Value::Object(b))
            if a.keys().all(|k| k == "_subtitle_flag" || b.contains_key(k)) =>
        {
            if let Some(extra) = b
                .keys()
                .find(|k| !a.contains_key(*k) && !unset_meta(a, &b[*k]))
            {
                return Some(format!(" 多出 {extra}"));
            }
            a.iter()
                .filter(|(k, _)| *k != "_subtitle_flag")
                .find_map(|(k, a)| Some(format!(".{k}{}", difference(a, &b[k])?)))
        }
        _ => (want != got).then(|| format!(" 期望 {want}，实际 {got}")),
    }
}

/// 收集差异，一次报告。
#[derive(Default)]
pub struct Diff(Vec<String>, usize);

impl Diff {
    pub fn eq(&mut self, label: &str, want: &Value, got: &Value) {
        self.1 += 1;
        if let Some(found) = difference(want, got) {
            self.0.push(format!("{label}{found}"));
        }
    }

    pub fn finish(self, least: usize) {
        assert!(
            self.0.is_empty(),
            "{} 处不一致：\n{}",
            self.0.len(),
            self.0[..self.0.len().min(40)].join("\n")
        );
        assert!(self.1 >= least, "只比较了 {} 项", self.1);
    }
}

pub fn media(spec: &Value) -> Option<MediaInfo> {
    Some(MediaInfo::from_dict(spec.as_object()?).unwrap())
}

pub fn torrent(spec: &Value) -> TorrentInfo {
    TorrentInfo::from_dict(spec.as_object().unwrap())
}

pub fn torrents(spec: &Value) -> Vec<TorrentInfo> {
    spec.as_array().into_iter().flatten().map(torrent).collect()
}

pub fn strings(spec: &Value) -> Vec<String> {
    spec.as_array()
        .into_iter()
        .flatten()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect()
}

pub fn targets(spec: &Value) -> BTreeSet<String> {
    strings(spec).into_iter().collect()
}

pub fn no_exists(spec: &Value) -> Option<mp_download::NoExists> {
    Some(
        spec.as_object()?
            .iter()
            .map(|(key, seasons)| {
                let seasons = seasons.as_object().unwrap().iter().map(|(season, item)| {
                    let season = season.parse().unwrap();
                    let int = |name: &str| item.get(name).map_or(Some(0), Value::as_i64);
                    let missing = mp_download::batch::selection::NotExistMediaInfo {
                        season: Some(season),
                        episodes: item["episodes"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|v| v.as_i64().unwrap())
                            .collect(),
                        total_episode: int("total_episode"),
                        start_episode: int("start_episode"),
                        require_complete_coverage: false,
                    };
                    (season, missing)
                });
                (key.clone(), seasons.collect())
            })
            .collect(),
    )
}

pub fn filter_params(spec: &Value) -> ExtraFilterParams {
    let text = |name: &str| spec.get(name).and_then(Value::as_str).map(str::to_owned);
    ExtraFilterParams {
        include: text("include"),
        exclude: text("exclude"),
        quality: text("quality"),
        resolution: text("resolution"),
        effect: text("effect"),
        size: text("size"),
    }
}

/// 只保留第一条的额外筛选。
pub fn first(spec: &Value) -> Option<mp_search::plan::CandidateFilter> {
    spec.get("candidate_filter")?.as_str()?;
    Some(Arc::new(|contexts: Vec<DownloadContext>| {
        contexts.into_iter().take(1).collect()
    }))
}

fn outcome(name: &str) -> SearchOutcome {
    [
        SearchOutcome::Success,
        SearchOutcome::Error,
        SearchOutcome::RateLimited,
        SearchOutcome::Forbidden,
        SearchOutcome::LoginInvalid,
        SearchOutcome::Timeout,
        SearchOutcome::Deferred,
        SearchOutcome::Skipped,
    ]
    .into_iter()
    .find(|outcome| outcome.as_str() == name)
    .unwrap()
}

pub fn wait_reason(value: &Value) -> Option<WaitReason> {
    [
        WaitReason::Busy,
        WaitReason::Cooldown,
        WaitReason::RateLimit,
        WaitReason::Failing,
    ]
    .into_iter()
    .find(|reason| Some(reason.as_str()) == value.as_str())
}

/// 固定时钟。
pub struct Fixed(pub Timestamp);

impl Clock for Fixed {
    fn now(&self) -> Timestamp {
        self.0
    }

    fn tz(&self) -> TimeZone {
        TimeZone::get("Asia/Shanghai").unwrap()
    }
}

/// 按场景应答的全部端口。
pub struct Stage {
    pub scenario: Value,
    pub calls: Mutex<Vec<Value>>,
    pub progress: Mutex<Vec<Value>>,
    successful: Mutex<bool>,
    discovered: Mutex<i64>,
}

impl Stage {
    pub fn new(scenario: &Value) -> Arc<Self> {
        Arc::new(Self {
            scenario: scenario.clone(),
            calls: Mutex::default(),
            progress: Mutex::default(),
            successful: Mutex::new(false),
            discovered: Mutex::new(7),
        })
    }

    fn call(&self, value: Value) {
        self.calls.lock().unwrap().push(value);
    }

    pub fn calls(&self) -> Value {
        Value::Array(self.calls.lock().unwrap().clone())
    }

    pub fn progress(&self) -> Value {
        Value::Array(self.progress.lock().unwrap().clone())
    }

    fn spec(&self, name: &str) -> &Value {
        self.scenario.get(name).unwrap_or(&Value::Null)
    }

    pub fn has_budget(&self) -> bool {
        self.spec("budget").is_object()
    }

    pub fn budget(self: &Arc<Self>) -> Option<Arc<dyn SiteBudget>> {
        self.has_budget()
            .then(|| Arc::clone(self) as Arc<dyn SiteBudget>)
    }

    /// 由本替身组成的搜索链。
    pub fn chain(self: &Arc<Self>, now: i64) -> SearchChain {
        let spec = self.spec("settings").clone();
        let int =
            |name: &str, default: i64| spec.get(name).map_or(default, |v| v.as_i64().unwrap());
        let settings = SearchSettings {
            resource_pages: int("pages", 1),
            max_name_limit: int("limit", 3),
            multiple_name: spec.get("multiple") == Some(&Value::Bool(true)),
            threadpool: usize::try_from(int("threadpool", 1)).unwrap(),
        };
        let mut deps = SearchDeps::new(
            Arc::clone(self) as _,
            Arc::clone(self) as _,
            Arc::clone(self) as _,
            Arc::clone(self) as _,
            Arc::new(move || settings),
        );
        deps.plugins = Arc::clone(self) as _;
        deps.sleeper = Arc::clone(self) as _;
        deps.clock = Arc::new(Fixed(Timestamp::from_second(now).unwrap()));
        let mut chain = SearchChain::new(deps);
        if let Some(budget) = self.budget() {
            chain = chain.with_budget(budget);
        }
        if self.spec("activity") == &Value::Bool(true) {
            chain = chain.with_activity(Arc::clone(self) as _);
        }
        chain
    }

    pub fn plan(&self) -> MediaSearchPlan {
        let spec = self.spec("plan");
        MediaSearchPlan {
            media: media(self.spec("media")).unwrap(),
            keyword: spec["keyword"].as_str().map(str::to_owned),
            no_exists: no_exists(&spec["no_exists"]),
            sites: spec["sites"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|v| v.as_i64().unwrap())
                .collect(),
            rule_groups: spec["rule_groups"]
                .is_array()
                .then(|| strings(&spec["rule_groups"])),
            by_imdb_id: spec["area"] == "imdbid",
            custom_words: strings(&spec["custom_words"]),
            filter_params: filter_params(&spec["filter_params"]),
            candidate_filter: first(spec),
        }
    }
}

fn kind(mtype: Option<MediaType>) -> Value {
    json!(mtype.map(MediaType::as_str))
}

impl SearchSites for Stage {
    fn indexers(&self) -> BoxFuture<'_, Result<Vec<Value>, String>> {
        Box::pin(async { Ok(self.spec("sites").as_array().cloned().unwrap_or_default()) })
    }

    fn search<'a>(
        &'a self,
        site: &'a Value,
        keyword: &'a str,
        mtype: Option<MediaType>,
        page: i64,
    ) -> BoxFuture<'a, SearchReport> {
        Box::pin(async move {
            tokio::task::yield_now().await;
            let id = &site["id"];
            self.call(json!(["search", id, keyword, kind(mtype), page]));
            let replies = self.spec("replies");
            let empty =
                json!({"items": [], "attempted": true, "outcome": "success", "raw_count": 0});
            let found = replies
                .get(format!("{id}:{page}:{keyword}"))
                .or_else(|| replies.get(format!("{id}:{page}")))
                .unwrap_or(&empty);
            SearchReport {
                torrents: found["items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|item| item.as_object().unwrap().clone())
                    .collect(),
                attempted: found["attempted"] == true,
                outcome: outcome(found["outcome"].as_str().unwrap()),
                error: found["error"].as_str().map(str::to_owned),
                raw_count: found["raw_count"]
                    .as_u64()
                    .map(|n| usize::try_from(n).unwrap()),
                has_more: found["has_more"].as_bool(),
            }
        })
    }

    fn page_size(&self, site: &Value, _keyword: &str) -> Option<i64> {
        self.spec("page_sizes")
            .get(site["id"].to_string())?
            .as_i64()
    }

    fn cooldown(&self, site: &Value) -> f64 {
        self.spec("cooldowns")
            .get(site["id"].to_string())
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
    }
}

impl MediaRecognizer for Stage {
    fn parse_options(&self) -> Arc<ParseOptions> {
        ParseOptions::default_shared()
    }

    fn recognize_media(
        &self,
        mtype: Option<MediaType>,
        identity: Option<(String, String)>,
    ) -> BoxFuture<'_, Result<Option<MediaInfo>, String>> {
        let (source, id) = identity.unzip();
        self.call(json!(["recognize", kind(mtype), source, id]));
        Box::pin(async { Ok(media(self.spec("recognize"))) })
    }

    fn supplement<'a>(
        &'a self,
        target: &'a MediaInfo,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        self.call(json!(["supplement", target.get("title")]));
        Box::pin(async { Ok(media(self.spec("supplement"))) })
    }

    fn recognize_by_meta<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        self.call(json!(["by_meta", meta.name(), false]));
        Box::pin(async { Ok(self.spec("by_meta").get(meta.name()).and_then(media)) })
    }
}

impl SearchConfig for Stage {
    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Value, String>> {
        Box::pin(async move { Ok(self.spec("config").get(key).cloned().unwrap_or_default()) })
    }

    fn site_uploads(&self) -> BoxFuture<'_, Result<Vec<SiteUpload>, String>> {
        Box::pin(async {
            Ok(self
                .spec("uploads")
                .as_array()
                .into_iter()
                .flatten()
                .map(|item| SiteUpload {
                    name: item[0].as_str().map(str::to_owned),
                    upload: item[1].as_f64(),
                })
                .collect())
        })
    }
}

impl SearchProgress for Stage {
    fn start(&self) {
        self.progress.lock().unwrap().push(json!(["start"]));
    }

    fn update(&self, value: f64, text: &str) {
        self.progress
            .lock()
            .unwrap()
            .push(json!(["update", value, text]));
    }

    fn end(&self) {
        self.progress.lock().unwrap().push(json!(["end"]));
    }
}

impl PluginResources for Stage {
    fn search<'a>(
        &'a self,
        keyword: &'a str,
        mtype: Option<MediaType>,
        page: i64,
    ) -> BoxFuture<'a, Vec<TorrentInfo>> {
        self.call(json!(["plugin", keyword, kind(mtype), page]));
        Box::pin(async move { torrents(&self.spec("plugins")[keyword]) })
    }
}

impl Sleeper for Stage {
    fn sleep(&self, seconds: u64) -> BoxFuture<'_, ()> {
        assert!((1..=10).contains(&seconds));
        self.call(json!(["sleep", 1, 10]));
        Box::pin(async {})
    }
}

impl SiteBudget for Stage {
    fn pending_site_ids(&self) -> Option<Vec<i64>> {
        let pending = self.spec("budget").get("pending")?.as_array()?;
        Some(pending.iter().map(|v| v.as_i64().unwrap()).collect())
    }

    fn acquire(
        &self,
        site_id: i64,
        minimum_interval: f64,
    ) -> BoxFuture<'_, Result<BudgetClaim, AcquireError>> {
        self.call(json!(["acquire", site_id, minimum_interval]));
        let refused = &self.spec("budget")["unavailable"][site_id.to_string()];
        let result = if refused.is_object() {
            Err(AcquireError::Unavailable(BudgetUnavailable {
                site_id,
                retry_at: refused["retry_at"].as_str().unwrap().to_owned(),
                wait_reason: wait_reason(&refused["wait_reason"]),
                consecutive_failures: refused["failures"].as_i64().unwrap_or(0),
                last_error: refused["last_error"].as_str().map(str::to_owned),
            }))
        } else {
            Ok(BudgetClaim {
                site_id,
                retry_at: String::new(),
                consecutive_failures: 0,
                lease_token: Some(format!("t{site_id}")),
            })
        };
        Box::pin(async { result })
    }

    fn record_request(&self, site_id: i64, candidates: usize) {
        self.call(json!(["request", site_id, candidates]));
    }

    fn record_success(&self, site_id: i64) {
        *self.successful.lock().unwrap() = true;
        self.call(json!(["success", site_id]));
    }

    fn has_successful_site(&self) -> bool {
        *self.successful.lock().unwrap()
    }

    fn finish<'a>(
        &'a self,
        claim: &'a BudgetClaim,
        observation: &'a Observation,
        deferral_seconds: f64,
    ) -> BoxFuture<'a, Result<bool, String>> {
        self.call(json!([
            "finish",
            claim.site_id,
            claim.lease_token,
            observation.outcome.as_str(),
            deferral_seconds
        ]));
        let result = match &self.spec("budget")["finish"][claim.site_id.to_string()] {
            Value::String(error) => Err(error.clone()),
            Value::Bool(released) => Ok(*released),
            _ => Ok(true),
        };
        Box::pin(async { result })
    }

    fn record_release_failure(&self) {
        self.call(json!(["release_failure"]));
    }

    fn abandon(&self, claim: BudgetClaim) {
        self.call(json!(["abandon", claim.site_id, claim.lease_token]));
    }
}

impl SearchActivity for Stage {
    fn plan_sites(&self, site_ids: &[i64]) {
        self.call(json!(["activity.plan", site_ids]));
    }

    fn discovered(&self) -> i64 {
        *self.discovered.lock().unwrap()
    }

    fn set_discovered(&self, count: i64) {
        *self.discovered.lock().unwrap() = count;
        self.call(json!(["activity.discovered", count]));
    }

    fn discover(&self, candidates: usize) {
        self.call(json!(["activity.discover", candidates]));
    }

    fn site(&self, activity: SiteActivity) {
        self.call(json!([
            "activity.site",
            activity.site_id,
            activity.name,
            activity.candidates,
            activity.status,
            activity.attempted
        ]));
    }

    fn resource(&self, torrent: &TorrentInfo, decision: &str, reason: Option<&str>) {
        self.call(json!([
            "activity.resource",
            torrent.title(),
            decision,
            reason
        ]));
    }

    fn rejected_by_rules(&self, torrent: &TorrentInfo, rejection: &RuleRejection) {
        self.resource(torrent, "rejected", Some(&rejection.reason));
    }
}

/// 上下文列表的字典形式。
pub fn dump<'a>(contexts: impl IntoIterator<Item = &'a DownloadContext>, now: i64) -> Value {
    let clock = Fixed(Timestamp::from_second(now).unwrap());
    contexts
        .into_iter()
        .map(|context| Value::Object(context.to_dict(clock.now(), &clock.tz())))
        .collect()
}

pub fn object(value: &Value) -> &Map<String, Value> {
    value.as_object().unwrap()
}
