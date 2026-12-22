//! 搜索条件的签名，以及检查点的恢复与保存。

use std::collections::BTreeSet;

use indexmap::IndexMap;
use jiff::Timestamp;
use mp_download::submission::context::media_text;
use mp_recognize::MediaInfo;
use mp_search::collection::{SearchCollection, Targets};
use mp_search::result::resource_targets;
use mp_search::sources::{SourceQuery, search_targets};
use mp_subscribe_queue::checkpoint::{CHECKPOINT_FORMAT, Checkpoint, encode};
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};

use super::{PLUGIN, RESTART_AFTER_SECONDS, SearchScan, minus};
use crate::error::{SearchFailure, SearchOutcome};
use crate::record::{Candidate, decode_all, decode_candidates, decode_identities, encode_identity};

fn field(media: &MediaInfo, name: &str) -> Value {
    media.get(name).cloned().unwrap_or_default()
}

fn media_type(media: &MediaInfo) -> Value {
    json!(media.media_type().map(mp_meta::MediaType::as_str))
}

/// 媒体身份；不同时已提交的目标一并作废。
pub(super) fn media_identity(media: &MediaInfo) -> String {
    encode(&json!({
        "source": field(media, "media_source"),
        "id": field(media, "media_id"),
        "type": media_type(media),
        "season": field(media, "season"),
        "episode_group": field(media, "episode_group"),
    }))
}

fn text(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

/// 恢复时间表：无法识别的时间视为已到，不能让任务一直等下去。
fn valid_time(at: &str) -> bool {
    at.parse::<Timestamp>().is_ok()
}

/// 已核对结构的检查点内容。
struct Saved {
    data: Checkpoint,
    identity: IndexMap<String, mp_search::result::IdentityRecord>,
    candidates: IndexMap<String, Candidate>,
    queries: IndexMap<String, SourceQuery>,
    keywords: Option<Vec<String>>,
    keyword_index: usize,
    retry: IndexMap<String, String>,
    retry_reasons: IndexMap<String, String>,
    recovery_failures: IndexMap<String, i64>,
    long_waits: IndexMap<String, (String, String)>,
    cooldowns: IndexMap<String, (Option<String>, Option<String>)>,
}

impl Saved {
    /// 格式不认识时为 `None`，内容损坏时为错误说明。
    fn decode(payload: &str) -> Result<Option<Self>, String> {
        let Some(data) = Checkpoint::decode(payload).map_err(|error| error.to_string())? else {
            return Ok(None);
        };
        let pair = |value: &Value| {
            let items = value.as_array().filter(|items| items.len() == 2)?;
            Some((items[0].clone(), items[1].clone()))
        };
        let optional = |value: Value| match value {
            Value::Null => Some(None),
            value => text(&value).map(Some),
        };
        let saved = Self {
            identity: decode_identities(&data.identity)?,
            candidates: decode_candidates(&data.candidates)?,
            queries: decode_all(&data.queries, "queries", |value| {
                Some(SourceQuery {
                    site: text(value.get("site")?)?,
                    keyword: text(value.get("keyword")?)?,
                })
            })?,
            keywords: match &data.keywords {
                None => None,
                Some(items) => Some(
                    items
                        .iter()
                        .map(text)
                        .collect::<Option<_>>()
                        .ok_or("keywords")?,
                ),
            },
            keyword_index: usize::try_from(data.keyword_index).map_err(|_| "keyword_index")?,
            retry: decode_all(&data.retry, "retry", text)?,
            retry_reasons: decode_all(&data.retry_reasons, "retry_reasons", text)?,
            recovery_failures: decode_all(
                &data.recovery_failures,
                "recovery_failures",
                Value::as_i64,
            )?,
            long_waits: decode_all(&data.long_waits, "long_waits", |value| {
                let (at, reason) = pair(value)?;
                Some((text(&at)?, text(&reason)?))
            })?,
            cooldowns: decode_all(&data.cooldowns, "cooldowns", |value| {
                let (reason, at) = pair(value)?;
                Some((optional(reason)?, optional(at)?))
            })?,
            data,
        };
        saved.check()?;
        Ok(Some(saved))
    }

    /// 各部分互相引用的键都存在。
    fn check(&self) -> Result<(), String> {
        let sources = &self.data.collection.sources;
        let known = |key: &String| sources.contains_key(key) && self.queries.contains_key(key);
        let complete = sources.keys().all(known)
            && self.queries.keys().all(known)
            && self.candidates.values().all(|item| known(&item.source))
            && self
                .candidates
                .keys()
                .all(|key| self.identity.contains_key(key));
        complete.then_some(()).ok_or_else(|| "sources".to_owned())
    }
}

impl SearchScan<'_> {
    /// 影响候选或范围的条件；`include_area` 为 `false` 时是格式 2 的写法。
    pub(super) async fn contract_signature(&self, include_area: bool) -> SearchOutcome<String> {
        let media = &self.plan.media;
        let config = &self.chain.deps().config;
        let get = async |key| {
            let value = config.get(key).await;
            value.map_err(|error| {
                SearchFailure::Search(mp_search::error::SearchError::Config(error))
            })
        };
        let words = &self.plan.custom_words;
        let sites: BTreeSet<&String> = self.sources.sites.keys().collect();
        let mut values = json!({
            "media": [
                field(media, "media_source"),
                field(media, "media_id"),
                media_type(media),
                field(media, "title"),
                field(media, "season"),
                field(media, "episode_group"),
            ],
            "keyword": self.plan.keyword,
            "custom_words": (!words.is_empty()).then_some(words),
            "rules": self.options.rules.clone().unwrap_or_else(|| json!(self.plan.rule_groups)),
            "filter": self.options.filter,
            "sites": sites,
            "full": self.full,
            "target_scope": self.options.target_scope,
            "prefer_complete": self.options.prefer_complete,
            "raw_title": false,
            "multiple_names": self.all_names(),
            "identifiers": get("CustomIdentifiers").await?,
            "release_groups": get("CustomReleaseGroups").await?,
            "filter_groups": get("UserFilterRuleGroups").await?,
        });
        if include_area {
            values["area"] = json!(if self.plan.by_imdb_id {
                "imdbid"
            } else {
                "title"
            });
        }
        if let Some(limit) = self.options.page_limit {
            values["page_limit"] = json!(limit);
        }
        Ok(Sha256::digest(encode(&values).as_bytes())
            .iter()
            .fold(String::new(), |out, byte| format!("{out}{byte:02x}")))
    }

    /// 恢复检查点；格式不认识或内容损坏时从第一页重新搜索，之后仍由提交前的缺集核对防止重复下载。
    pub(super) async fn restore(&mut self, payload: &str) -> SearchOutcome<()> {
        match Saved::decode(payload) {
            Ok(Some(saved)) => self.resume(saved).await,
            Ok(None) => {
                self.restart = true;
                Ok(())
            }
            Err(error) => {
                tracing::warn!(
                    "{} 的搜索进度无法读取，从第一页重新搜索：{error}",
                    self.title()
                );
                self.restart = true;
                Ok(())
            }
        }
    }

    async fn resume(&mut self, saved: Saved) -> SearchOutcome<()> {
        let data = saved.data;
        let mut matches = data.contract.as_deref() == Some(self.contract.as_str());
        if data.format < CHECKPOINT_FORMAT {
            // 旧签名不含搜索范围，实际关键词须与当前的编号或名称搜索方式一致
            let legacy = self.contract_signature(false).await?;
            if data.contract.as_deref() == Some(legacy.as_str()) {
                matches = self.legacy_area_matches(&saved.queries);
            }
        }
        self.restart = !matches || self.now_seconds() - data.saved_at > RESTART_AFTER_SECONDS;
        self.collection = data.collection;
        self.identity = saved.identity;
        self.candidates = saved.candidates;
        self.attempted = data.attempted;
        self.sources.queries = saved.queries;
        self.sources.keyword_index = saved.keyword_index;
        self.retry = saved.retry;
        self.retry.retain(|_, at| valid_time(at));
        self.retry_reasons = saved.retry_reasons;
        self.recovery_failures = saved.recovery_failures;
        self.submitted = data.submitted;
        self.first_pass_done = data.first_pass_done;
        self.long_waits = saved.long_waits;
        self.long_waits.retain(|_, (at, _)| valid_time(at));
        self.cooldowns = saved.cooldowns;
        if data.media_identity != self.media_identity {
            self.restart = true;
            self.collection.settled.clear();
            self.submitted.clear();
        }
        if !self.restart {
            let dropped = minus(&self.collection.targets, &search_targets(&self.plan));
            self.collection.settle(&dropped);
            self.restore_target_scope();
            if let Some(keywords) = saved.keywords {
                self.sources.keywords = keywords;
            }
        }
        Ok(())
    }

    fn legacy_area_matches(&self, queries: &IndexMap<String, SourceQuery>) -> bool {
        let imdb_id = media_text(&self.plan.media, "imdb_id").filter(|id| !id.is_empty());
        let keywords: BTreeSet<&str> = queries
            .values()
            .filter(|query| query.site != PLUGIN)
            .map(|query| query.keyword.as_str())
            .collect();
        let by_imdb = imdb_id
            .as_deref()
            .is_some_and(|id| keywords == BTreeSet::from([id]));
        by_imdb == (self.plan.by_imdb_id && imdb_id.is_some())
    }

    /// 新增的目标复用已识别的元数据并重新评估候选，各来源补查第一页后继续历史页。
    fn restore_target_scope(&mut self) {
        let fresh = minus(&search_targets(&self.plan), &self.collection.targets);
        if fresh.is_empty() {
            return;
        }
        self.attempted.clear();
        self.collection.targets.extend(fresh);
        for record in self.identity.values_mut() {
            if record.source.is_some() && record.targets.is_some() {
                record.targets = Some(resource_targets(
                    &record.meta,
                    &self.collection.targets,
                    &self.plan.media,
                ));
            }
        }
        for source in self.collection.sources.values_mut() {
            if !source.exhausted && !source.failed {
                source.last_request_at = 0.0;
            }
        }
    }

    /// 搜索条件变化或进度过旧：只保留已提交的目标，从第一页重新搜索。
    pub(super) async fn reset_changed_contract(&mut self) -> SearchOutcome<()> {
        self.collection = SearchCollection {
            settled: std::mem::take(&mut self.collection.settled),
            ..SearchCollection::new(search_targets(&self.plan))
        };
        self.identity.clear();
        self.candidates.clear();
        self.live.clear();
        self.retry.clear();
        self.retry_reasons.clear();
        self.recovery_failures.clear();
        self.first_pass_done = false;
        self.long_waits.clear();
        self.cooldowns.clear();
        self.sources.queries.clear();
        self.sources.keyword_index = 0;
        self.attempted.clear();
        self.restart = false;
        self.add_sources(self.all_names());
        self.checkpoint().await
    }

    /// 当前进度；只保存仍覆盖剩余缺集的候选及其识别结果，避免检查点随翻页无限增长。
    #[must_use]
    pub fn state(&self) -> Checkpoint {
        let kept: IndexMap<&String, &Candidate> = self
            .candidates
            .iter()
            .filter(|(key, _)| !self.coverage(key).is_empty())
            .collect();
        let retry = |items: &IndexMap<String, String>| -> Map<String, Value> {
            items
                .iter()
                .map(|(key, value)| (key.clone(), json!(value)))
                .collect()
        };
        Checkpoint {
            format: CHECKPOINT_FORMAT,
            contract: Some(self.contract.clone()),
            media_identity: self.media_identity.clone(),
            collection: self.collection.clone(),
            identity: kept
                .keys()
                .filter_map(|key| Some(((*key).clone(), encode_identity(self.identity.get(*key)?))))
                .collect(),
            candidates: kept
                .iter()
                .map(|(key, candidate)| ((*key).clone(), candidate.encode()))
                .collect(),
            attempted: self
                .attempted
                .iter()
                .filter(|key| kept.contains_key(key))
                .cloned()
                .collect::<Targets>(),
            queries: self
                .sources
                .queries
                .iter()
                .map(|(key, query)| {
                    let value = json!({"site": query.site, "keyword": query.keyword});
                    (key.clone(), value)
                })
                .collect(),
            keywords: Some(self.sources.keywords.iter().map(|k| json!(k)).collect()),
            keyword_index: i64::try_from(self.sources.keyword_index).unwrap_or(i64::MAX),
            retry: retry(&self.retry),
            retry_reasons: retry(&self.retry_reasons),
            recovery_failures: self
                .recovery_failures
                .iter()
                .filter(|(key, _)| kept.contains_key(key))
                .map(|(key, count)| (key.clone(), json!(count)))
                .collect(),
            submitted: self.submitted.clone(),
            first_pass_done: self.first_pass_done,
            long_waits: self
                .long_waits
                .iter()
                .map(|(key, wait)| (key.clone(), json!(wait)))
                .collect(),
            cooldowns: self
                .cooldowns
                .iter()
                .map(|(key, record)| (key.clone(), json!(record)))
                .collect(),
            saved_at: self.now_seconds(),
        }
    }

    /// 保存当前进度；内容没有变化时不写。
    ///
    /// 写入被拒绝说明任务已不属于本执行者，错误向上传递，之后不再请求站点或提交下载。
    pub(super) async fn checkpoint(&mut self) -> SearchOutcome<()> {
        let state = self.state();
        let body = encode(&state.body());
        if self.has_checkpoint && self.saved_body.as_ref() == Some(&body) {
            return Ok(());
        }
        self.run.save(&state.encode()).await?;
        self.has_checkpoint = true;
        self.saved_body = Some(body);
        Ok(())
    }
}
