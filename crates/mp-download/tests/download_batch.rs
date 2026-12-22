//! 批量下载与缺集计算的对拍回放（工单 #58）。
//!
//! 基准由 `scripts/export_download_batch_contract.py` 从 Python 版导出：`batch.json` 调用真实
//! `DownloadChain.batch_download`，`existence.json` 调用真实 `get_no_exists_info`，两边替换相同的边界（见导出
//! 脚本说明）。这里用脚本化端口重放每个场景，逐项比较边界事件序列、已下载候选、剩余缺集与候选最终状态。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use indexmap::IndexMap;
use mp_download::batch::{BatchOptions, BatchPort, NoExists, NotExistMediaInfo, batch_download};
use mp_download::existence::{
    ExistenceError, ExistenceSource, ExistingMedia, ItemQuery, MediaServerQueryError,
    NoExistsOptions, get_no_exists_info,
};
use mp_download::pending::{ConfirmedPendingDownload, PendingReconciliationResult};
use mp_download::submission::{
    BoxFuture, DownloadContext, SubmissionError, SubmitArgs, SubmitOutcome, SubscriptionGovernance,
    TorrentInfo,
};
use mp_history::download_failure::DownloadFailureSnapshot;
use mp_history::download_pending::DownloadPendingSnapshot;
use mp_meta::{MediaType, MetaInfo, ParseOptions, parse_metainfo};
use mp_recognize::MediaInfo;
use mp_torrent::{FetchOutcome, TorrentContent};
use serde_json::{Map, Value, json};

fn contract(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/download_batch")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn text(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

fn ints(value: &Value) -> Vec<i64> {
    value
        .as_array()
        .map(|items| items.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default()
}

fn media_info(spec: &Value) -> Option<MediaInfo> {
    let map = spec.as_object().filter(|m| !m.is_empty())?;
    Some(MediaInfo::from_dict(map).unwrap())
}

fn meta_info(title: &str, episodes: Option<&Value>, options: &ParseOptions) -> MetaInfo {
    let mut meta = parse_metainfo(title, None, None, options);
    if let Some(episodes) = episodes {
        let items = ints(episodes);
        if !items.is_empty() {
            meta.set_episode_list(&items);
        }
    }
    meta
}

fn context(spec: &Value, options: &ParseOptions) -> DownloadContext {
    let mut ctx = DownloadContext {
        meta: Some(meta_info(
            spec["meta"].as_str().unwrap(),
            spec.get("episodes"),
            options,
        )),
        media: media_info(&spec["media"]),
        torrent: Some(TorrentInfo::from_dict(spec["torrent"].as_object().unwrap())),
        ..DownloadContext::default()
    };
    if let Some(status) = spec.get("match_status") {
        ctx.match_status = text(status);
    }
    if let Some(allowed) = spec.get("allowed_episodes") {
        ctx.allowed_episodes = Some(ints(allowed).into_iter().collect());
    }
    ctx
}

fn title_of(ctx: &DownloadContext) -> String {
    ctx.torrent
        .as_ref()
        .and_then(TorrentInfo::title)
        .unwrap_or_default()
}

fn missing(spec: &Value) -> Option<NoExists> {
    let map = spec.as_object()?;
    let mut no_exists = NoExists::new();
    for (key, seasons) in map {
        let mut entry = IndexMap::new();
        for (season, info) in seasons.as_object().unwrap() {
            entry.insert(
                season.parse::<i64>().unwrap(),
                NotExistMediaInfo {
                    season: info["season"].as_i64(),
                    episodes: ints(&info["episodes"]),
                    total_episode: info["total_episode"].as_i64(),
                    start_episode: info["start_episode"].as_i64(),
                    require_complete_coverage: info["require_complete_coverage"]
                        .as_bool()
                        .unwrap_or(false),
                },
            );
        }
        no_exists.insert(key.clone(), entry);
    }
    Some(no_exists)
}

fn dump_missing(no_exists: &NoExists) -> Value {
    Value::Array(
        no_exists
            .iter()
            .map(|(key, seasons)| {
                json!([
                    key,
                    seasons
                        .iter()
                        .map(|(season, info)| {
                            let mut episodes = info.episodes.clone();
                            episodes.sort_unstable();
                            json!([season, {
                                "season": info.season,
                                "episodes": episodes,
                                "total_episode": info.total_episode,
                                "start_episode": info.start_episode,
                                "require_complete_coverage": info.require_complete_coverage,
                            }])
                        })
                        .collect::<Vec<_>>()
                ])
            })
            .collect(),
    )
}

fn snapshot(spec: &Value) -> DownloadPendingSnapshot {
    DownloadPendingSnapshot {
        pending_key: text(&spec["pending_key"]).unwrap_or_default(),
        target_key: text(&spec["target_key"]).unwrap_or_default(),
        submitted_at: "2026-12-19 10:00:00".into(),
        expires_at: "2026-12-19 12:00:00".into(),
        media_type: spec.get("media_type").and_then(text),
        season: spec.get("season").and_then(Value::as_i64),
        episodes: spec.get("episodes").map(ints),
        torrent_name: spec.get("torrent_name").and_then(text),
        source: spec.get("source").and_then(text),
        payload: spec.get("payload").and_then(Value::as_object).cloned(),
        ..DownloadPendingSnapshot::default()
    }
}

// ------------------------------------------------------------------------------------------ 批量端口

struct ScriptedBatch {
    scenario: Value,
    options: ParseOptions,
    video_extensions: Vec<String>,
    events: Mutex<Vec<Value>>,
    responses: Mutex<HashMap<String, Vec<String>>>,
    submits: Mutex<usize>,
    stopped: AtomicBool,
}

impl ScriptedBatch {
    fn push(&self, event: Value) {
        self.events.lock().unwrap().push(event);
    }
}

impl BatchPort for ScriptedBatch {
    fn resource_selection<'a>(
        &'a self,
        contexts: &'a [DownloadContext],
        _downloader: Option<&'a str>,
        _origin: Option<&'a str>,
    ) -> BoxFuture<'a, Option<Vec<DownloadContext>>> {
        Box::pin(async move {
            let order = self.scenario.get("selection")?.as_array()?;
            Some(
                order
                    .iter()
                    .map(|title| {
                        contexts
                            .iter()
                            .find(|c| title_of(c) == title.as_str().unwrap())
                            .unwrap()
                            .clone()
                    })
                    .collect(),
            )
        })
    }

    fn sort_contexts(&self, contexts: Vec<DownloadContext>) -> BoxFuture<'_, Vec<DownloadContext>> {
        Box::pin(async move {
            let Some(order) = self.scenario.get("sort").and_then(Value::as_array) else {
                return contexts;
            };
            let position = |c: &DownloadContext| {
                order
                    .iter()
                    .position(|t| t.as_str() == Some(title_of(c).as_str()))
                    .unwrap()
            };
            let mut sorted = contexts;
            sorted.sort_by_key(position);
            sorted
        })
    }

    fn active_failures<'a>(
        &'a self,
        fingerprints: &'a [String],
    ) -> BoxFuture<'a, Result<HashMap<String, DownloadFailureSnapshot>, String>> {
        Box::pin(async move {
            self.push(json!(["failures", fingerprints]));
            let ledger = self.scenario["ledger"].as_object().unwrap();
            Ok(fingerprints
                .iter()
                .filter_map(|fp| {
                    let entry = ledger.get(fp)?;
                    Some((
                        fp.clone(),
                        DownloadFailureSnapshot {
                            fingerprint: fp.clone(),
                            error_message: text(&entry["error_message"]),
                            next_retry_at: text(&entry["next_retry_at"]),
                        },
                    ))
                })
                .collect())
        })
    }

    fn reconcile_pending<'a>(
        &'a self,
        target_keys: &'a [String],
    ) -> BoxFuture<'a, Result<PendingReconciliationResult, SubmissionError>> {
        Box::pin(async move {
            self.push(json!(["reconcile", target_keys]));
            let Some(pending) = self.scenario.get("pending").filter(|p| !p.is_null()) else {
                return Ok(PendingReconciliationResult::default());
            };
            Ok(PendingReconciliationResult {
                still_pending: pending["still"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(snapshot)
                    .collect(),
                confirmed: pending["confirmed"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|item| {
                        let torrent = item["torrent"].as_str().unwrap();
                        let mut fields = Map::new();
                        fields.insert("title".into(), Value::from(torrent));
                        ConfirmedPendingDownload {
                            record: snapshot(&item["record"]),
                            context: DownloadContext {
                                meta: Some(meta_info(torrent, None, &self.options)),
                                media: media_info(&item["media"]),
                                torrent: Some(TorrentInfo::from_dict(&fields)),
                                ..DownloadContext::default()
                            },
                            downloader: Some("qb".into()),
                            download_hash: format!(
                                "hash-{}",
                                item["record"]["pending_key"].as_str().unwrap()
                            ),
                        }
                    })
                    .collect(),
                released: Vec::new(),
            })
        })
    }

    fn download_single<'a>(
        &'a self,
        context: &'a mut DownloadContext,
        args: &'a SubmitArgs,
        _governance: Option<&'a dyn SubscriptionGovernance>,
    ) -> BoxFuture<'a, Result<SubmitOutcome, SubmissionError>> {
        Box::pin(async move {
            let title = title_of(context);
            let payload = args.torrent_content.as_ref().map(|c| match c {
                TorrentContent::Bytes(_) => "bytes",
                TorrentContent::Magnet(_) => "magnet",
            });
            self.push(json!([
                "submit",
                title,
                args.episodes.as_ref().map(|e| e.iter().copied().collect::<Vec<_>>()),
                payload,
                {
                    "save_path": args.save_path,
                    "channel": args.channel,
                    "source": args.source,
                    "userid": args.userid,
                    "username": args.username,
                    "downloader": args.downloader,
                    "custom_words": args.custom_words,
                }
            ]));
            let count = {
                let mut submits = self.submits.lock().unwrap();
                *submits += 1;
                *submits
            };
            if let Some(after) = self.scenario.get("stop_after").and_then(Value::as_u64)
                && count >= usize::try_from(after).unwrap()
            {
                self.stopped.store(true, Ordering::SeqCst);
            }
            let answer = {
                let mut responses = self.responses.lock().unwrap();
                responses
                    .get_mut(&title)
                    .filter(|queue| !queue.is_empty())
                    .map_or_else(|| "accept".to_owned(), |queue| queue.remove(0))
            };
            Ok(if answer == "accept" {
                SubmitOutcome {
                    hash: Some(format!("hash-{count}")),
                    error: None,
                }
            } else {
                SubmitOutcome {
                    hash: None,
                    error: Some(answer.strip_prefix("reject:").unwrap_or(&answer).to_owned()),
                }
            })
        })
    }

    fn fetch_torrent<'a>(&'a self, torrent: &'a TorrentInfo) -> BoxFuture<'a, FetchOutcome> {
        Box::pin(async move {
            let title = torrent.title().unwrap_or_default();
            self.push(json!(["fetch", title]));
            let spec = self
                .scenario
                .get("torrents")
                .and_then(|t| t.get(&title))
                .cloned()
                .unwrap_or_else(|| json!({"files": []}));
            if let Some(failure) = spec.get("failure") {
                return FetchOutcome {
                    failure: text(failure),
                    ..FetchOutcome::default()
                };
            }
            if spec.get("empty").is_some() {
                return FetchOutcome::default();
            }
            if spec.get("magnet").is_some() {
                return FetchOutcome {
                    content: Some(TorrentContent::Magnet("magnet:?xt=urn:btih:abcdef".into())),
                    ..FetchOutcome::default()
                };
            }
            FetchOutcome {
                content: Some(TorrentContent::Bytes(b"torrent".to_vec())),
                files: spec["files"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|f| f.as_str().unwrap().to_owned())
                    .collect(),
                ..FetchOutcome::default()
            }
        })
    }

    fn record_failure<'a>(
        &'a self,
        context: &'a DownloadContext,
        error_msg: &'a str,
        downloader: Option<&'a str>,
        source: Option<&'a str>,
        ttl_seconds: i64,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.push(json!([
                "record_failure",
                title_of(context),
                error_msg,
                downloader,
                source,
                ttl_seconds
            ]));
        })
    }

    fn parse_options(&self) -> &ParseOptions {
        &self.options
    }

    fn video_extensions(&self) -> &[String] {
        &self.video_extensions
    }

    fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }
}

struct RecordingGovernance<'a>(&'a ScriptedBatch);

impl SubscriptionGovernance for RecordingGovernance<'_> {
    fn report(&self, context: &DownloadContext, decision: &str, reason: Option<&str>) {
        self.0
            .push(json!(["report", title_of(context), decision, reason]));
    }
}

fn batch_options(spec: &Value) -> BatchOptions {
    let get = |key: &str| spec.get(key).and_then(text);
    BatchOptions {
        save_path: get("save_path"),
        channel: get("channel"),
        source: get("source"),
        userid: spec.get("userid").cloned().unwrap_or(Value::Null),
        username: get("username"),
        downloader: get("downloader"),
        custom_words: get("custom_words"),
    }
}

#[tokio::test]
async fn batch_download_matches_python() {
    let document = contract("batch.json");
    let video_extensions: Vec<String> = document["video_extensions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e.as_str().unwrap().to_owned())
        .collect();
    let scenarios = document["scenarios"].as_array().unwrap();
    assert!(scenarios.len() >= 30);
    for scenario in scenarios {
        let name = scenario["name"].as_str().unwrap();
        let options = ParseOptions::default();
        let contexts: Vec<DownloadContext> = scenario["contexts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|spec| context(spec, &options))
            .collect();
        let responses: HashMap<String, Vec<String>> = scenario
            .get("responses")
            .and_then(Value::as_object)
            .map(|map| {
                map.iter()
                    .map(|(k, v)| {
                        (
                            k.clone(),
                            v.as_array()
                                .unwrap()
                                .iter()
                                .map(|i| i.as_str().unwrap().to_owned())
                                .collect(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let port = ScriptedBatch {
            scenario: scenario.clone(),
            options,
            video_extensions: video_extensions.clone(),
            events: Mutex::new(Vec::new()),
            responses: Mutex::new(responses),
            submits: Mutex::new(0),
            stopped: AtomicBool::new(false),
        };
        let governance = RecordingGovernance(&port);
        let governance: Option<&dyn SubscriptionGovernance> = scenario
            .get("governance")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            .then_some(&governance as &dyn SubscriptionGovernance);
        let allowed: Option<BTreeSet<i64>> = scenario
            .get("allowed")
            .filter(|v| !v.is_null())
            .map(|v| ints(v).into_iter().collect());
        let opts = batch_options(scenario.get("options").unwrap_or(&Value::Null));
        let outcome = batch_download(
            &port,
            contexts,
            missing(&scenario["no_exists"]),
            &opts,
            governance,
            allowed,
        )
        .await
        .unwrap();
        let (downloaded, remaining) = (&outcome.downloaded, &outcome.no_exists);
        let by_title: BTreeMap<String, &DownloadContext> =
            outcome.contexts.iter().map(|c| (title_of(c), c)).collect();
        let events = port.events.lock().unwrap().clone();
        assert_eq!(Value::Array(events), scenario["events"], "{name}: 边界事件");
        let titles: Vec<String> = downloaded.iter().map(title_of).collect();
        assert_eq!(json!(titles), scenario["downloaded"], "{name}: 已下载");
        assert_eq!(
            remaining.as_ref().map_or(Value::Null, dump_missing),
            scenario["remaining"],
            "{name}: 剩余缺集"
        );
        // 候选的最终识别集数、完整覆盖标记与允许集（待人工确认而被排除的候选不在准备后的列表里）。
        for expected in scenario["contexts_after"].as_array().unwrap() {
            let title = expected[0].as_str().unwrap();
            let Some(ctx) = by_title.get(title) else {
                continue;
            };
            let meta = ctx.meta.as_ref().unwrap();
            let actual = json!([
                title,
                meta.episode_list(),
                ctx.confirmed_full_coverage,
                ctx.allowed_episodes
                    .as_ref()
                    .map(|a| a.iter().copied().collect::<Vec<_>>())
            ]);
            assert_eq!(&actual, expected, "{name}: 候选 {title} 的最终状态");
        }
    }
}

// ------------------------------------------------------------------------------------------ 缺集端口

struct ScriptedExistence {
    scenario: Value,
    events: Mutex<Vec<Value>>,
}

impl ExistenceSource for ScriptedExistence {
    fn server_names(&self) -> Vec<String> {
        self.scenario
            .get("servers")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(|s| s.as_str().unwrap().to_owned())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn get_item_id<'a>(
        &'a self,
        query: &'a ItemQuery,
    ) -> BoxFuture<'a, Result<Option<String>, String>> {
        Box::pin(async move {
            self.events.lock().unwrap().push(json!([
                "item",
                query.server,
                query.mtype.as_deref().unwrap_or_default(),
                query.title,
                query.year,
                query.media_source,
                query.media_id,
                query.season
            ]));
            Ok(self
                .scenario
                .get("items")
                .and_then(|items| items.get(query.server.as_deref().unwrap_or("")))
                .and_then(text))
        })
    }

    fn media_exists<'a>(
        &'a self,
        media: &'a MediaInfo,
        itemid: Option<&'a str>,
        server: Option<&'a str>,
        raise_on_query_failure: bool,
    ) -> BoxFuture<'a, Result<Option<ExistingMedia>, MediaServerQueryError>> {
        Box::pin(async move {
            self.events.lock().unwrap().push(json!([
                "exists",
                server,
                itemid,
                raise_on_query_failure,
                media.title()
            ]));
            let answer = self
                .scenario
                .get("exists")
                .and_then(|e| e.get(server.unwrap_or("")))
                .cloned()
                .unwrap_or(Value::Null);
            if answer == "fail" {
                if raise_on_query_failure {
                    return Err(MediaServerQueryError(format!(
                        "{} 查询失败",
                        server.unwrap_or("None")
                    )));
                }
                return Ok(None);
            }
            if answer.is_null() {
                return Ok(None);
            }
            Ok(Some(ExistingMedia {
                seasons: answer["seasons"]
                    .as_object()
                    .unwrap()
                    .iter()
                    .map(|(k, v)| (k.parse().unwrap(), ints(v)))
                    .collect(),
            }))
        })
    }

    fn recognize_media<'a>(
        &'a self,
        mtype: Option<MediaType>,
        media_source: &'a str,
        media_id: &'a str,
        episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Option<MediaInfo>> {
        Box::pin(async move {
            self.events.lock().unwrap().push(json!([
                "recognize",
                mtype.map(MediaType::as_str),
                media_source,
                media_id,
                episode_group
            ]));
            media_info(self.scenario.get("recognized").unwrap_or(&Value::Null))
        })
    }
}

#[tokio::test]
async fn get_no_exists_info_matches_python() {
    let document = contract("existence.json");
    let scenarios = document["scenarios"].as_array().unwrap();
    assert!(scenarios.len() >= 20);
    let options = ParseOptions::default();
    for scenario in scenarios {
        let name = scenario["name"].as_str().unwrap();
        let source = ScriptedExistence {
            scenario: scenario.clone(),
            events: Mutex::new(Vec::new()),
        };
        let meta = parse_metainfo(scenario["meta"].as_str().unwrap(), None, None, &options);
        let media = media_info(&scenario["media"]).unwrap();
        let totals: BTreeMap<i64, i64> = scenario
            .get("totals")
            .and_then(Value::as_object)
            .map(|m| {
                m.iter()
                    .map(|(k, v)| (k.parse().unwrap(), v.as_i64().unwrap()))
                    .collect()
            })
            .unwrap_or_default();
        let flags = NoExistsOptions {
            totals,
            totals_are_episode_numbers: scenario
                .get("totals_are_episode_numbers")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            raise_on_query_failure: scenario
                .get("raise_on_query_failure")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            strict: false,
        };
        let initial = scenario
            .get("no_exists")
            .and_then(missing)
            .unwrap_or_default();
        let result = match get_no_exists_info(&source, &meta, &media, initial, &flags).await {
            Ok((exists, no_exists)) => {
                json!({"exists": exists, "no_exists": dump_missing(&no_exists)})
            }
            Err(ExistenceError::Query(error)) => json!({"error": error.0}),
            Err(error) => panic!("{name}: {error}"),
        };
        assert_eq!(result, scenario["result"], "{name}: 结果");
        let events = source.events.lock().unwrap().clone();
        assert_eq!(Value::Array(events), scenario["events"], "{name}: 边界事件");
    }
}
