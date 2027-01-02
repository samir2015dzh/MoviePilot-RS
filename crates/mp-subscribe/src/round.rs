//! 一轮搜索、匹配或刷新的业务活动（Python `app/application/subscription/activity.py` 的
//! `SubscriptionActivityRun`、`SubscriptionActivityService`、`queued_activity` 与 `settled_activity`）。
//!
//! 业务代码在 [`ActivityService::scope`] 内执行，把站点请求与资源结论记到传入的 [`ActivityRun`]；开始与结束各
//! 保存一次。活动只是观测：读写失败记日志，不影响业务结果，也不会让已提交的下载重做。
//!
//! 资源摘要最多 [`DETAIL_LIMIT`] 条，只含标题、站点、结论、原因与下载回执，不含下载地址、passkey、磁力链接或
//! 站点原始响应；计数和去重标识不受条数限制。
//!
//! # 与 Python 的差异
//!
//! - Python 用上下文变量让深层代码取得当前轮次，这里显式传递 `Arc<ActivityRun>`；
//! - 执行中的 future 被丢弃时不再收口，活动停在最近一次保存的状态，等同 Python 进程中断：恢复执行会沿用同一
//!   任务标识继续累计。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use indexmap::IndexMap;
use jiff::Timestamp;
use mp_download::submission::TorrentInfo;
use mp_runtime::clock::Clock;
use mp_search::rules::RuleRejection;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::activity::{self, RULE_FIELDS, SubscriptionActivity, activity_time, new_hex};
use crate::error::SubscribeResult;
use crate::model::SubscriptionSnapshot;

/// 资源摘要与执行记录的条数上限（Python `DETAIL_LIMIT`）。
pub const DETAIL_LIMIT: usize = 100;
/// 标题保留的字符数。
const TITLE_LIMIT: usize = 500;
/// 没有给出原因的拒绝。
const DEFAULT_REJECTION: &str = "不符合订阅筛选条件";

/// 按业务重要性排列资源摘要；未知结论与“相关”同级。
fn decision_rank(decision: &str) -> u8 {
    match decision {
        "rejected" => 1,
        "qualified" => 2,
        "failed" => 3,
        "submitted" => 4,
        _ => 0,
    }
}

fn item_rank(item: &Map<String, Value>) -> u8 {
    decision_rank(item.get("decision").and_then(Value::as_str).unwrap_or(""))
}

/// 明细里的对象列表，忽略旧记录中的不兼容值。
fn detail_objects(details: &Map<String, Value>, field: &str) -> Vec<Map<String, Value>> {
    details
        .get(field)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .cloned()
        .collect()
}

fn int(map: &Map<String, Value>, name: &str) -> i64 {
    map.get(name).and_then(Value::as_i64).unwrap_or(0)
}

/// 本轮执行的订阅条件。
fn rules(subscribe: &SubscriptionSnapshot) -> Value {
    let dict = subscribe.to_dict();
    RULE_FIELDS
        .into_iter()
        .map(|name| (name.to_owned(), dict.get(name).cloned().unwrap_or_default()))
        .collect::<Map<_, _>>()
        .into()
}

/// 一条资源中可以写入活动的事实。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ActivityResource {
    /// 站点
    pub site_id: Option<i64>,
    /// 站点名称
    pub site_name: Option<String>,
    /// 标题
    pub title: Option<String>,
    /// 下载回执（Python `Context.subscription_download`），只在结论为 `submitted` 时保存
    pub download: Option<Map<String, Value>>,
    /// 淘汰它的规则组逐档的表达式与结论，只在结论为 `rejected` 时保存
    pub priority_levels: Vec<Value>,
}

impl From<&TorrentInfo> for ActivityResource {
    fn from(torrent: &TorrentInfo) -> Self {
        Self {
            site_id: torrent.site(),
            site_name: torrent.site_name(),
            title: torrent.title(),
            download: None,
            priority_levels: Vec::new(),
        }
    }
}

impl ActivityResource {
    fn title(&self) -> String {
        // 与 Python `str(None)` 一致：键由它计算，换写法会让恢复的轮次重复计数。
        self.title
            .as_deref()
            .unwrap_or("None")
            .chars()
            .take(TITLE_LIMIT)
            .collect()
    }

    /// 站点与标题得出的去重键。
    fn key(&self, title: &str) -> String {
        let site = self
            .site_id
            .map_or_else(|| "None".to_owned(), |id| id.to_string());
        let mut key = mp_outbox::sha256_hex(format!("{site}:{title}").as_bytes());
        key.truncate(32);
        key
    }
}

/// 一次站点请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivitySite<'a> {
    /// 站点
    pub site_id: i64,
    /// 站点名称；为空时沿用已记录的名称
    pub name: &'a str,
    /// 本次返回的候选数
    pub candidates: i64,
    /// 状态：请求结论、`received`、`waiting`、`deferred` 或 `failed`
    pub status: &'a str,
    /// 是否实际请求了站点；`None` 时除 `waiting` 外都算
    pub attempted: Option<bool>,
}

#[derive(Debug, Default)]
struct State {
    status: String,
    started_at: String,
    finished_at: Option<String>,
    counts: Map<String, Value>,
    details: Map<String, Value>,
    resources: IndexMap<String, Map<String, Value>>,
    related: BTreeSet<String>,
    rejected: BTreeMap<String, String>,
    qualified: BTreeSet<String>,
    submitted: BTreeSet<String>,
    failed: BTreeSet<String>,
    sites: IndexMap<i64, Map<String, Value>>,
    requested_sites: BTreeSet<i64>,
    planned_sites: BTreeSet<i64>,
    /// 资源列表与拒绝原因汇总尚未写回明细
    stale: bool,
}

impl State {
    fn set(&mut self, name: &str, count: i64) {
        self.counts.insert(name.to_owned(), count.into());
    }

    fn add(&mut self, name: &str, count: i64) {
        self.set(name, int(&self.counts, name) + count);
    }

    fn set_len(&mut self, name: &str, len: usize) {
        self.set(name, i64::try_from(len).unwrap_or(i64::MAX));
    }

    /// 同步拒绝计数；原因汇总留到读取明细时再算，这里只决定它是否存在，以保持键的次序。
    fn sync_rejections(&mut self) {
        self.set_len("rejected", self.rejected.len());
        if self.rejected.is_empty() {
            self.details.shift_remove("rejection_reasons");
        } else if !self.details.contains_key("rejection_reasons") {
            self.details.insert("rejection_reasons".into(), json!({}));
        }
    }

    /// 汇总推迟的明细：重要的资源在前，拒绝原因按数量降序、文案升序。
    fn settle_details(&mut self) {
        if !std::mem::take(&mut self.stale) {
            return;
        }
        let mut resources: Vec<&Map<String, Value>> = self.resources.values().collect();
        resources.sort_by_key(|item| std::cmp::Reverse(item_rank(item)));
        let resources: Vec<Value> = resources
            .into_iter()
            .map(|item| Value::Object(item.clone()))
            .collect();
        self.details.insert("resources".into(), resources.into());
        self.settle_reasons();
    }

    fn settle_reasons(&mut self) {
        if self.rejected.is_empty() {
            return;
        }
        let mut totals: HashMap<&str, i64> = HashMap::new();
        for reason in self.rejected.values() {
            *totals.entry(reason).or_default() += 1;
        }
        let mut totals: Vec<(&str, i64)> = totals.into_iter().collect();
        totals.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        let reasons: Map<String, Value> = totals
            .into_iter()
            .map(|(reason, count)| (reason.to_owned(), count.into()))
            .collect();
        self.details
            .insert("rejection_reasons".into(), reasons.into());
    }

    /// 摘要已满时让出最不重要的一条，拒绝项不能挤掉下载回执。
    fn make_room(&mut self, key: &str, decision: &str) {
        if self.resources.contains_key(key) || self.resources.len() < DETAIL_LIMIT {
            return;
        }
        let lowest = self
            .resources
            .iter()
            .map(|(key, item)| (item_rank(item), key))
            .min_by_key(|(rank, _)| *rank)
            .map(|(rank, key)| (rank, key.clone()));
        if let Some((rank, lowest)) = lowest
            && decision_rank(decision) > rank
        {
            self.resources.shift_remove(&lowest);
        }
    }

    fn plan(&mut self, site_ids: &[i64]) {
        self.planned_sites.extend(site_ids);
        let planned = i64::try_from(self.planned_sites.len()).unwrap_or(i64::MAX);
        self.set("sites", int(&self.counts, "sites").max(planned));
    }

    /// 写回站点失败与等待数。
    fn count_sites(&mut self) {
        let count = |states: [&str; 2]| {
            self.sites
                .values()
                .filter_map(|site| site.get("status").and_then(Value::as_str))
                .filter(|status| states.contains(status))
                .count()
        };
        let (failed, waiting) = (count(["failed", "error"]), count(["waiting", "deferred"]));
        self.set_len("failed_sites", failed);
        self.set_len("waiting_sites", waiting);
    }

    fn reason(&mut self, reason: impl Into<String>) {
        self.details.insert("reason".into(), reason.into().into());
    }

    /// 按下载回执与站点事实收口；部分失败不隐去，也不冒充全部成功。
    fn settle(&mut self) {
        if self.status != "running" {
            return;
        }
        self.count_sites();
        let failures = int(&self.counts, "failed_sites");
        if int(&self.counts, "submitted") != 0 {
            "completed".clone_into(&mut self.status);
        } else if int(&self.counts, "download_failed") != 0 {
            "failed".clone_into(&mut self.status);
            self.reason("本轮下载提交未成功，可在资源详情中查看处理结果");
        } else if failures != 0 && failures == int(&self.counts, "sites") {
            "failed".clone_into(&mut self.status);
            self.reason("本轮站点请求均未成功，可在站点详情和运行日志中查看");
        } else if int(&self.counts, "qualified") != 0 {
            "not_submitted".clone_into(&mut self.status);
        } else {
            "empty".clone_into(&mut self.status);
        }
        if self.details.contains_key("reason") {
            return;
        }
        let rejected = int(&self.counts, "rejected");
        if failures != 0 {
            self.reason(format!(
                "本轮有 {failures} 个站点请求未成功，其余处理结果已保留"
            ));
        } else if rejected != 0 && int(&self.counts, "qualified") == 0 {
            let reasons: Vec<String> = self
                .details
                .get("rejection_reasons")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
                .take(3)
                .map(|(name, count)| format!("{name}（{count}）"))
                .collect();
            let reasons = if reasons.is_empty() {
                DEFAULT_REJECTION.to_owned()
            } else {
                reasons.join("；")
            };
            self.reason(format!(
                "匹配到 {rejected} 个相关资源，均未通过过滤条件：{reasons}"
            ));
        }
    }
}

/// 线程安全地累计一轮业务结果（Python `SubscriptionActivityRun`）。
#[derive(Debug)]
pub struct ActivityRun {
    activity_key: String,
    event_id: String,
    kind: String,
    source: String,
    rules: Value,
    state: Mutex<State>,
}

impl ActivityRun {
    /// 冻结本轮订阅条件；`run_id` 为空时生成新的事件标识。
    #[must_use]
    pub fn new(
        subscribe: &SubscriptionSnapshot,
        kind: &str,
        source: &str,
        run_id: Option<&str>,
        now: Timestamp,
    ) -> Self {
        let rules = rules(subscribe);
        let counts = [
            "sites",
            "requested_sites",
            "discovered",
            "related",
            "rejected",
            "qualified",
            "submitted",
            "initial_submitted",
            "upgrade_submitted",
            "full_upgrade_submitted",
        ]
        .into_iter()
        .map(|name| (name.to_owned(), 0.into()))
        .collect();
        let mut details = Map::new();
        details.insert("rules".into(), rules.clone());
        details.insert("resources".into(), json!([]));
        details.insert("sites".into(), json!([]));
        Self {
            activity_key: subscribe.activity_key.clone().unwrap_or_default(),
            event_id: run_id
                .filter(|id| !id.is_empty())
                .map_or_else(new_hex, str::to_owned),
            kind: kind.to_owned(),
            source: source.to_owned(),
            rules,
            state: Mutex::new(State {
                status: "running".into(),
                started_at: activity_time(now),
                counts,
                details,
                ..State::default()
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 事件标识。
    #[must_use]
    pub fn event_id(&self) -> &str {
        &self.event_id
    }

    /// 当前状态。
    #[must_use]
    pub fn status(&self) -> String {
        self.lock().status.clone()
    }

    /// 由业务结果明确设置状态；不为 `running` 时收口不再改写。
    pub fn set_status(&self, status: &str) {
        status.clone_into(&mut self.lock().status);
    }

    /// 改写开始时间：同一批匹配的订阅共用批次开始时间。
    pub fn set_started_at(&self, started_at: &str) {
        started_at.clone_into(&mut self.lock().started_at);
    }

    /// 一项计数；没有时为 0。
    #[must_use]
    pub fn count(&self, name: &str) -> i64 {
        int(&self.lock().counts, name)
    }

    /// 改写一项计数。
    pub fn set_count(&self, name: &str, count: i64) {
        self.lock().set(name, count);
    }

    /// 一项明细。
    #[must_use]
    pub fn detail(&self, name: &str) -> Option<Value> {
        let mut state = self.lock();
        state.settle_details();
        state.details.get(name).cloned()
    }

    /// 改写一项明细，例如 `reason`、`phase` 或 `candidate_scope`。
    pub fn set_detail(&self, name: &str, value: Value) {
        let mut state = self.lock();
        state.settle_details();
        state.details.insert(name.to_owned(), value);
    }

    /// 按站点与标题去重，记录一条资源的结论（`related`、`rejected`、`qualified`、`failed` 或 `submitted`）
    /// 与用户可理解的原因。已提交的资源不会再退回其他结论。
    pub fn resource(&self, resource: &ActivityResource, decision: &str, reason: Option<&str>) {
        let title = resource.title();
        let key = resource.key(&title);
        let mut guard = self.lock();
        let state = &mut *guard;
        if state.related.insert(key.clone()) {
            state.add("related", 1);
        } else if state.resources.get(&key).is_some_and(|previous| {
            previous.get("decision").and_then(Value::as_str) == Some(decision)
                && previous.get("reason").and_then(Value::as_str) == reason
                && previous
                    .get("priority_levels")
                    .and_then(Value::as_array)
                    .map_or(&[][..], Vec::as_slice)
                    == resource.priority_levels
        }) {
            return;
        }
        if matches!(decision, "qualified" | "submitted") && state.qualified.insert(key.clone()) {
            state.add("qualified", 1);
        }
        if decision == "submitted" && state.submitted.insert(key.clone()) {
            state.add("submitted", 1);
            let field = |name| resource.download.as_ref()?.get(name);
            match field("submission_type").and_then(Value::as_str) {
                Some("initial") => state.add("initial_submitted", 1),
                Some("upgrade") => {
                    state.add("upgrade_submitted", 1);
                    if field("best_version_full").is_some_and(truthy) {
                        state.add("full_upgrade_submitted", 1);
                    }
                }
                _ => {}
            }
            state.failed.remove(&key);
        }
        if decision == "failed" && !state.submitted.contains(&key) {
            state.failed.insert(key.clone());
        }
        if decision == "rejected"
            && ![&state.qualified, &state.submitted, &state.failed]
                .iter()
                .any(|known| known.contains(&key))
        {
            let reason = reason
                .filter(|r| !r.is_empty())
                .unwrap_or(DEFAULT_REJECTION);
            state.rejected.insert(key.clone(), reason.to_owned());
        } else if matches!(decision, "qualified" | "submitted" | "failed") {
            state.rejected.remove(&key);
        }
        state.sync_rejections();
        state.set_len("download_failed", state.failed.len());
        let (decision, reason) = if state.submitted.contains(&key) {
            ("submitted", None)
        } else {
            (decision, reason)
        };
        let receipt = (decision == "submitted")
            .then(|| {
                resource
                    .download
                    .as_ref()
                    .filter(|receipt| !receipt.is_empty())
                    .map(|receipt| Value::Object(receipt.clone()))
                    .or_else(|| {
                        state
                            .resources
                            .get(&key)?
                            .get("subscription_download")
                            .cloned()
                    })
            })
            .flatten();
        state.make_room(&key, decision);
        if state.resources.contains_key(&key) || state.resources.len() < DETAIL_LIMIT {
            let Value::Object(mut item) = json!({
                "resource_id": key,
                "title": title,
                "site": resource.site_name.as_deref().unwrap_or(""),
                "decision": decision,
                "reason": reason,
                "subscription_download": receipt,
            }) else {
                unreachable!("宏生成的是对象")
            };
            if decision == "rejected" && !resource.priority_levels.is_empty() {
                let levels = Value::Array(resource.priority_levels.clone());
                item.insert("priority_levels".into(), levels);
            }
            state.resources.insert(key, item);
        }
        let omitted = state.related.len().saturating_sub(DETAIL_LIMIT);
        state
            .details
            .insert("resources_omitted".into(), omitted.into());
        state.stale = true;
    }

    /// 记录一条资源没通过优先级规则，以及规则组逐档的结论。
    pub fn rejected_by_rules(&self, torrent: &TorrentInfo, rejection: &RuleRejection) {
        let mut resource = ActivityResource::from(torrent);
        resource.priority_levels.clone_from(&rejection.levels);
        self.resource(&resource, "rejected", Some(&rejection.reason));
    }

    /// 累计同轮实际计划过的站点；恢复时只补查一个站点也保留原计划的总数。
    pub fn plan_sites(&self, site_ids: &[i64]) {
        self.lock().plan(site_ids);
    }

    /// 累计插件等额外来源返回的候选数。
    pub fn discover(&self, candidates: i64) {
        self.lock().add("discovered", candidates);
    }

    /// 累计一次站点请求。
    pub fn site(&self, site: &ActivitySite<'_>) {
        let mut state = self.lock();
        state.plan(&[site.site_id]);
        let previous = state.sites.get(&site.site_id);
        let candidates = site.candidates + previous.map_or(0, |item| int(item, "candidates"));
        let name = if site.name.is_empty() {
            previous
                .and_then(|item| item.get("name")?.as_str())
                .filter(|name| !name.is_empty())
                .map_or_else(|| site.site_id.to_string(), str::to_owned)
        } else {
            site.name.to_owned()
        };
        let attempted = site.attempted.unwrap_or(site.status != "waiting");
        let Value::Object(item) = json!({
            "id": site.site_id,
            "name": name,
            "candidates": candidates,
            "status": site.status,
            "attempted": attempted,
        }) else {
            unreachable!("宏生成的是对象")
        };
        state.sites.insert(site.site_id, item);
        if attempted {
            state.requested_sites.insert(site.site_id);
        }
        let requested = state.requested_sites.len();
        state.set_len("requested_sites", requested);
        state.add("discovered", site.candidates);
        let sites: Vec<Value> = state.sites.values().cloned().map(Value::Object).collect();
        state.details.insert("sites".into(), sites.into());
    }

    /// 当前计数与明细的快照。
    #[must_use]
    pub fn snapshot(&self) -> SubscriptionActivity {
        let mut state = self.lock();
        state.count_sites();
        state.settle_details();
        let mut tracking = Map::new();
        let texts = |keys: &BTreeSet<String>| -> Value { keys.iter().cloned().collect() };
        let ids = |ids: &BTreeSet<i64>| -> Value { ids.iter().map(ToString::to_string).collect() };
        let rejected: Value = state
            .rejected
            .iter()
            .map(|(key, reason)| format!("{key}:{reason}"))
            .collect();
        for (name, value) in [
            ("related", texts(&state.related)),
            ("rejected", rejected),
            ("qualified", texts(&state.qualified)),
            ("submitted", texts(&state.submitted)),
            ("failed", texts(&state.failed)),
            ("requested_sites", ids(&state.requested_sites)),
            ("planned_sites", ids(&state.planned_sites)),
        ] {
            tracking.insert(name.to_owned(), value);
        }
        SubscriptionActivity {
            activity_key: self.activity_key.clone(),
            event_id: self.event_id.clone(),
            kind: self.kind.clone(),
            source: self.source.clone(),
            status: state.status.clone(),
            started_at: state.started_at.clone(),
            finished_at: state.finished_at.clone(),
            counts: state.counts.clone(),
            details: state.details.clone(),
            tracking,
        }
    }

    /// 恢复同一轮次已保存的事实，重试不会重复计算已统计的候选。
    pub fn restore(&self, event: &SubscriptionActivity) {
        let mut guard = self.lock();
        let state = &mut *guard;
        state.started_at.clone_from(&event.started_at);
        for (name, count) in &event.counts {
            state.counts.insert(name.clone(), count.clone());
        }
        for (name, value) in &event.details {
            state.details.insert(name.clone(), value.clone());
        }
        if event.details.get("phase").and_then(Value::as_str) == Some("queued") {
            state.details.insert("rules".into(), self.rules.clone());
        }
        let entries = |name: &str| {
            event
                .tracking
                .get(name)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter(|entry| !entry.is_empty())
        };
        state.related.extend(entries("related").map(str::to_owned));
        for entry in entries("rejected") {
            let (key, reason) = entry.split_once(':').unwrap_or((entry, ""));
            if !key.is_empty() {
                let reason = if reason.is_empty() {
                    DEFAULT_REJECTION
                } else {
                    reason
                };
                state.rejected.insert(key.to_owned(), reason.to_owned());
            }
        }
        state
            .qualified
            .extend(entries("qualified").map(str::to_owned));
        state
            .submitted
            .extend(entries("submitted").map(str::to_owned));
        state.failed.extend(entries("failed").map(str::to_owned));
        let ids = |name| entries(name).filter_map(|id| id.parse::<i64>().ok());
        state.requested_sites.extend(ids("requested_sites"));
        state.planned_sites.extend(ids("planned_sites"));
        for item in detail_objects(&state.details, "resources") {
            let text = |name: &str| item.get(name).and_then(Value::as_str);
            let Some(key) = text("resource_id").map(str::to_owned) else {
                continue;
            };
            let known = state.rejected.contains_key(&key)
                || [&state.qualified, &state.submitted, &state.failed]
                    .iter()
                    .any(|keys| keys.contains(&key));
            if text("decision") == Some("rejected") && !known {
                let reason = text("reason")
                    .filter(|r| !r.is_empty())
                    .unwrap_or(DEFAULT_REJECTION);
                state.rejected.insert(key.clone(), reason.to_owned());
            }
            state.resources.insert(key, item);
        }
        state.sync_rejections();
        state.settle_reasons();
        for item in detail_objects(&state.details, "sites") {
            let Some(id) = item.get("id").and_then(Value::as_i64) else {
                continue;
            };
            let attempted = item.get("attempted").map_or_else(
                || item.get("status").and_then(Value::as_str) != Some("waiting"),
                |attempted| attempted == &Value::Bool(true),
            );
            if attempted {
                state.requested_sites.insert(id);
            }
            state.sites.insert(id, item);
        }
        for name in ["retry_at", "reason", "pending_site_ids", "phase"] {
            state.details.shift_remove(name);
        }
    }

    /// 按业务结果收口，并追加本次执行的记录。
    fn close(&self, end: Option<&RoundEnd>, attempt: &Attempt, now: Timestamp) {
        let mut guard = self.lock();
        let state = &mut *guard;
        state.settle_details();
        match end {
            None => state.settle(),
            Some(RoundEnd::Deferred { retry_at, site_ids }) => {
                "waiting".clone_into(&mut state.status);
                state
                    .details
                    .insert("retry_at".into(), retry_at.as_str().into());
                state.reason("站点暂时忙，系统会自动继续搜索");
                state
                    .details
                    .insert("pending_site_ids".into(), site_ids.as_slice().into());
            }
            Some(RoundEnd::Cancelled) => {
                "cancelled".clone_into(&mut state.status);
                state.reason("本轮处理已停止，已提交的下载保持有效");
            }
            Some(RoundEnd::Failed) => {
                "failed".clone_into(&mut state.status);
                state.reason("本轮处理出现异常，请查看运行日志了解原因");
            }
        }
        let finished_at = activity_time(now);
        let counts: Map<String, Value> = state
            .counts
            .iter()
            .map(|(name, count)| {
                let before = int(&attempt.counts, name);
                (name.clone(), (count.as_i64().unwrap_or(0) - before).into())
            })
            .collect();
        let mut attempts: Vec<Value> = detail_objects(&state.details, "attempts")
            .into_iter()
            .map(Value::Object)
            .collect();
        attempts.push(json!({
            "started_at": attempt.started_at,
            "finished_at": finished_at,
            "status": state.status,
            "counts": counts,
            "rules": self.rules,
        }));
        let excess = attempts.len().saturating_sub(DETAIL_LIMIT);
        attempts.drain(..excess);
        state.details.insert("attempts".into(), attempts.into());
        state.finished_at = Some(finished_at);
    }
}

/// Python 的真值判断。
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// 搜索请求入队时的活动，事件标识与任务相同，执行时沿用（Python `queued_activity`）。订阅没有归属键时为
/// `None`。
#[must_use]
pub fn queued_activity(
    subscribe: &SubscriptionSnapshot,
    task_id: &str,
    source: &str,
    retry_at: Option<&str>,
    now: Timestamp,
) -> Option<SubscriptionActivity> {
    subscribe.activity_key.as_ref().filter(|k| !k.is_empty())?;
    let run = ActivityRun::new(subscribe, "search", source, Some(task_id), now);
    run.set_status("waiting");
    run.set_detail("phase", "queued".into());
    run.set_detail("reason", "搜索请求已安排，系统会按顺序处理".into());
    if let Some(retry_at) = retry_at.filter(|at| !at.is_empty()) {
        run.set_detail("retry_at", retry_at.into());
    }
    Some(run.snapshot())
}

/// 以队列终态收口尚未结束的活动（Python `settled_activity`）；活动已结束或任务不在终态时为 `None`。
#[must_use]
pub fn settled_activity(
    event: &SubscriptionActivity,
    state: &str,
    finished_at: Option<&str>,
    now: Timestamp,
) -> Option<SubscriptionActivity> {
    if !matches!(event.status.as_str(), "running" | "waiting") {
        return None;
    }
    let (status, reason) = match state {
        "completed" => ("completed", "本次搜索已处理结束"),
        "failed" => ("failed", "本次搜索处理失败"),
        "cancelled" | "skipped" => ("cancelled", "本次搜索已停止"),
        _ => return None,
    };
    let mut settled = event.clone();
    settled.details.shift_remove("retry_at");
    settled.details.insert("reason".into(), reason.into());
    status.clone_into(&mut settled.status);
    settled.finished_at = Some(
        finished_at
            .filter(|at| !at.is_empty())
            .map_or_else(|| activity_time(now), str::to_owned),
    );
    Some(settled)
}

/// 一轮没有正常返回的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoundEnd {
    /// 站点暂时不可用，稍后继续（Python `SubscriptionSearchDeferred`）
    Deferred {
        /// 继续的时间
        retry_at: String,
        /// 仍待查询的站点
        site_ids: Vec<i64>,
    },
    /// 已请求取消（Python `SubscriptionSearchCancelled`）
    Cancelled,
    /// 其他错误
    Failed,
}

/// 业务错误在活动里的归类。
pub trait RoundError {
    /// 本轮以什么方式结束。
    fn round_end(&self) -> RoundEnd {
        RoundEnd::Failed
    }
}

/// 一次执行开始时的事实，用来得出这一次的增量。
#[derive(Debug)]
struct Attempt {
    started_at: String,
    counts: Map<String, Value>,
}

/// 在业务执行边界保存轮次（Python `SubscriptionActivityService`）。
#[derive(Clone)]
pub struct ActivityService {
    pool: PgPool,
    clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for ActivityService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActivityService").finish_non_exhaustive()
    }
}

impl ActivityService {
    /// 以连接池和时钟创建。
    #[must_use]
    pub fn new(pool: PgPool, clock: Arc<dyn Clock>) -> Self {
        Self { pool, clock }
    }

    /// 尽力保存轮次；失败只记日志。没有归属键的订阅不保存。
    pub async fn save(&self, run: &ActivityRun) {
        if run.activity_key.is_empty() {
            return;
        }
        if let Err(error) = self.try_save(&run.snapshot()).await {
            tracing::error!("订阅活动保存失败：{error}");
        }
    }

    async fn try_save(&self, event: &SubscriptionActivity) -> SubscribeResult<()> {
        let mut tx = self.pool.begin().await?;
        activity::save(&mut tx, event).await?;
        tx.commit().await?;
        Ok(())
    }

    /// 已保存的同一轮次。
    async fn previous(&self, run: &ActivityRun) -> SubscribeResult<Option<SubscriptionActivity>> {
        let mut conn = self.pool.acquire().await?;
        activity::get(&mut conn, &run.activity_key, &run.event_id).await
    }

    /// 执行一轮业务，保存开始与结束事实。
    ///
    /// 给出 `run_id`（搜索任务标识）时先恢复同一轮次已保存的进度。推迟、取消与失败由错误的
    /// [`RoundError::round_end`] 归类，错误原样返回；正常返回时按计数得出状态，业务已用
    /// [`ActivityRun::set_status`] 设置过的不改写。
    ///
    /// # Errors
    ///
    /// 原样返回 `work` 的错误；活动读写失败不会成为错误。
    pub async fn scope<T, E, F, Fut>(
        &self,
        subscribe: &SubscriptionSnapshot,
        kind: &str,
        source: &str,
        run_id: Option<&str>,
        work: F,
    ) -> Result<T, E>
    where
        E: RoundError,
        F: FnOnce(Arc<ActivityRun>) -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        let run = Arc::new(ActivityRun::new(
            subscribe,
            kind,
            source,
            run_id,
            self.clock.now(),
        ));
        if run_id.is_some_and(|id| !id.is_empty()) && !run.activity_key.is_empty() {
            match self.previous(&run).await {
                Ok(Some(previous)) => run.restore(&previous),
                Ok(None) => {}
                Err(error) => tracing::error!("订阅活动进度读取失败：{error}"),
            }
        }
        let attempt = Attempt {
            started_at: activity_time(self.clock.now()),
            counts: run.lock().counts.clone(),
        };
        self.save(&run).await;
        let result = work(Arc::clone(&run)).await;
        let end = result.as_ref().err().map(RoundError::round_end);
        run.close(end.as_ref(), &attempt, self.clock.now());
        self.save(&run).await;
        result
    }
}
