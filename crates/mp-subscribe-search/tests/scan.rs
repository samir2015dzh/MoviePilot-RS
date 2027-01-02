//! `contracts/subscribe_search/scan.json`：逐页搜索的分页、提交、推迟、检查点与恢复，与 Python `SearchScan` 对拍。
//!
//! 每个场景跑两遍：一遍各轮从本实现写的检查点恢复，另一遍每轮都从 Python 写的检查点恢复。

#[path = "../../mp-search/tests/support/mod.rs"]
mod stage;
mod support;

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use mp_download::submission::DownloadContext;
use mp_history::download_failure::DownloadFailureSnapshot;
use mp_meta::MediaType;
use mp_search::collection::Targets;
use mp_search::ports::SiteBudget;
use mp_subscribe::lookup::BoxFuture;
use mp_subscribe_search::error::{SearchFailure, SearchOutcome};
use mp_subscribe_search::scan::{Cooldowns, ScanOptions, ScanRun, SearchScan};
use serde_json::{Value, json};
use stage::{Diff, Stage};

/// 按场景应答的宿主。
struct Host {
    stage: Arc<Stage>,
    budget: Option<Arc<dyn SiteBudget>>,
    movie: bool,
    stops: AtomicU64,
    clock: AtomicU64,
    saved: Mutex<Vec<String>>,
    cleared: Mutex<bool>,
    batches: Mutex<Vec<Value>>,
}

impl Host {
    fn new(stage: &Arc<Stage>, movie: bool) -> Self {
        Self {
            budget: stage.budget(),
            stage: Arc::clone(stage),
            movie,
            stops: AtomicU64::new(0),
            clock: AtomicU64::new(0),
            saved: Mutex::default(),
            cleared: Mutex::default(),
            batches: Mutex::default(),
        }
    }

    fn step(&self) -> &Value {
        &self.stage.scenario
    }

    fn titled(&self, field: &str, context: &DownloadContext) -> bool {
        let title = title(context);
        self.step()[field]
            .as_array()
            .is_some_and(|titles| titles.contains(&title))
    }
}

fn title(context: &DownloadContext) -> Value {
    json!(context.torrent.as_ref().unwrap().title())
}

fn text(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

fn resource(context: &DownloadContext, field: &str) -> Value {
    let torrent = context.torrent.as_ref().unwrap();
    torrent.get(field).cloned().unwrap_or_default()
}

impl ScanRun for Host {
    fn stopping(&self) -> BoxFuture<'_, SearchOutcome<bool>> {
        let count = self.stops.fetch_add(1, Ordering::SeqCst) + 1;
        let limit = self.step()["stop_after"].as_u64();
        Box::pin(async move { Ok(limit.is_some_and(|limit| count > limit)) })
    }

    fn budget(&self) -> Option<&Arc<dyn SiteBudget>> {
        self.budget.as_ref()
    }

    fn elapsed(&self) -> f64 {
        let count = self.clock.fetch_add(1, Ordering::SeqCst) + 1;
        let limit = self.step()["slice_after"].as_u64();
        if limit.is_some_and(|limit| count >= limit) {
            60.0
        } else {
            0.0
        }
    }

    fn save<'a>(&'a self, payload: &'a str) -> BoxFuture<'a, SearchOutcome<()>> {
        let mut saved = self.saved.lock().unwrap();
        let limit = self.step()["lose_after"].as_u64();
        let lost = limit.is_some_and(|limit| saved.len() as u64 >= limit);
        if !lost {
            saved.push(payload.to_owned());
        }
        let result = if lost {
            Err(SearchFailure::LostLease)
        } else {
            Ok(())
        };
        Box::pin(async { result })
    }

    fn clear(&self) -> BoxFuture<'_, SearchOutcome<()>> {
        *self.cleared.lock().unwrap() = true;
        Box::pin(async { Ok(()) })
    }

    fn filter(
        &self,
        contexts: Vec<DownloadContext>,
    ) -> BoxFuture<'_, SearchOutcome<Vec<DownloadContext>>> {
        let kept = contexts.into_iter().filter(|c| !self.titled("reject", c));
        let kept = kept.collect();
        Box::pin(async { Ok(kept) })
    }

    fn submit<'a>(
        &'a self,
        contexts: Vec<DownloadContext>,
        goals: &'a Targets,
    ) -> BoxFuture<'a, SearchOutcome<Targets>> {
        let mut settled = Targets::new();
        for context in contexts.iter().filter(|c| !self.titled("fail", c)) {
            settled.extend(covered(context, self.movie, goals));
        }
        let items: Vec<Value> = contexts
            .iter()
            .map(|c| {
                json!([
                    title(c),
                    resource(c, "enclosure"),
                    resource(c, "pri_order"),
                    resource(c, "search_resource_id")
                ])
            })
            .collect();
        let batch = json!({"goals": goals, "settled": settled, "items": items});
        self.batches.lock().unwrap().push(batch);
        Box::pin(async { Ok(settled) })
    }

    fn cooldowns<'a>(
        &'a self,
        contexts: &'a [DownloadContext],
    ) -> BoxFuture<'a, SearchOutcome<Cooldowns>> {
        let titles: Vec<Value> = contexts.iter().map(title).collect();
        self.stage
            .calls
            .lock()
            .unwrap()
            .push(json!(["cooldowns", titles]));
        let cooling = &self.step()["cooling"];
        let found = contexts.iter().filter_map(|context| {
            let record = cooling.get(title(context).as_str()?)?;
            let failure = DownloadFailureSnapshot {
                fingerprint: String::new(),
                error_message: text(&record[0]),
                next_retry_at: text(&record[1]),
            };
            Some((
                resource(context, "search_resource_id").as_str()?.to_owned(),
                failure,
            ))
        });
        let found = found.collect();
        Box::pin(async { Ok(found) })
    }
}

/// 替身下载链按标题识别出的集结算目标，与导出脚本的 `covered` 相同。
fn covered(context: &DownloadContext, movie: bool, goals: &Targets) -> Targets {
    let meta = context.meta.as_ref().unwrap();
    let (seasons, episodes) = (meta.season_list(), meta.episode_list());
    goals
        .iter()
        .filter(|goal| {
            let Some((season, episode)) = goal.split_once(':') else {
                return movie;
            };
            let episode = episode.parse().ok();
            seasons.contains(&season.parse().unwrap())
                && (episodes.is_empty() || episode.is_some_and(|e| episodes.contains(&e)))
        })
        .cloned()
        .collect()
}

fn options(step: &Value) -> ScanOptions {
    let spec = &step["options"];
    let filter = step["plan"].get("filter_params").cloned();
    ScanOptions {
        full: spec["full"] == true,
        complete_scan: spec["complete_scan"].as_bool(),
        page_limit: spec["page_limit"].as_i64(),
        prefer_complete: spec["prefer_complete"] == true,
        target_scope: None,
        rules: spec.get("rules").cloned(),
        filter: filter.unwrap_or_default(),
    }
}

/// 检查点内容；识别属性的写法两边不同，由恢复后的行为核对。
fn without_meta(payload: &str) -> Value {
    let mut data: Value = serde_json::from_str(payload).unwrap();
    for record in data["identity"].as_object_mut().unwrap().values_mut() {
        record.as_object_mut().unwrap().shift_remove("meta");
    }
    data
}

/// 执行一轮，返回结果与之后的检查点。
async fn run_round(step: &Value, checkpoint: Option<&str>, now: i64) -> (Value, Option<String>) {
    let stage = Stage::new(step);
    let plan = stage.plan();
    let host = Host::new(&stage, plan.media.media_type() == Some(MediaType::Movie));
    let at = step["now"].as_i64().unwrap_or(now);
    // 预算由宿主提供，搜索链自己不再持有
    let chain = stage.chain(at);
    let logs = support::capture();
    let mut scan = SearchScan::new(&host, chain, plan, options(step), checkpoint)
        .await
        .unwrap();
    let result = scan.run().await;
    let progress = scan.progress_text();
    let ended = !progress.starts_with("已搜到");
    let end = match result {
        Ok(()) => json!({"ended": ended}),
        Err(SearchFailure::Deferred(e)) => json!({"deferred": {
            "retry_at": e.retry_at, "site_ids": e.site_ids,
            "wait_reason": e.wait_reason.map_or("slice", mp_search::ports::WaitReason::as_str), "message": e.message,
        }}),
        Err(SearchFailure::Sites(error)) => json!({"failed": error}),
        Err(error @ SearchFailure::LostLease) => json!({"lost": error.to_string()}),
        Err(error) => panic!("{error}"),
    };
    let saved = host.saved.lock().unwrap().clone();
    let last = saved.last().cloned();
    let last = last.or_else(|| checkpoint.map(str::to_owned));
    let cleared = *host.cleared.lock().unwrap();
    let mut out = json!({
        "checkpoints": saved.iter().map(|payload| without_meta(payload)).collect::<Vec<_>>(),
        "batches": *host.batches.lock().unwrap(),
        "logs": logs.take(),
        "end": end,
        "remaining": scan.collection.remaining(),
        "submitted": scan.submitted,
        "progress": progress,
        "cooldown": scan.cooldown_text(),
        "calls": stage.calls(),
        "contract": scan.state().contract,
    });
    if cleared {
        out["cleared"] = json!(true);
    }
    (out, last.filter(|_| !cleared))
}

/// 替身调用中两边写法不同的参数。
fn calls(value: &Value) -> Value {
    let calls = value.as_array().unwrap().iter().map(|call| {
        let mut call = call.clone();
        if call[0] == "by_meta" {
            call = json!(["by_meta", call[1]]);
        }
        call
    });
    calls.collect()
}

#[tokio::test]
async fn scans_match_python() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../contracts/subscribe_search/scan.json"
    );
    let contract: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let now = contract["now"].as_i64().unwrap();
    let mut diff = Diff::default();
    for resume_python in [false, true] {
        for scenario in contract["scans"].as_array().unwrap() {
            let name = scenario["name"].as_str().unwrap();
            let mut checkpoint: Option<String> = None;
            for (at, round) in scenario["rounds"].as_array().unwrap().iter().enumerate() {
                let (step, want) = (&round["step"], &round["result"]);
                let given = text(&round["checkpoint"]);
                let rewritten = ["legacy", "edit", "drop"]
                    .iter()
                    .any(|field| step.get(field).is_some());
                if resume_python || rewritten {
                    checkpoint.clone_from(&given);
                }
                assert_eq!(checkpoint.is_some(), given.is_some(), "{name} 第 {at} 轮");
                let (got, next) = run_round(step, checkpoint.as_deref(), now).await;
                checkpoint = next;
                for (field, want) in want.as_object().unwrap() {
                    let label =
                        format!("{name} 第 {at} 轮（Python 检查点 {resume_python}）{field}");
                    match field.as_str() {
                        "restart" | "legacy_contract" => {}
                        "calls" => diff.eq(&label, &calls(want), &calls(&got[field])),
                        // 出错提醒每天只写一次，第二遍不再出现
                        "logs" if resume_python => {}
                        _ => diff.eq(&label, want, &got[field]),
                    }
                }
            }
        }
    }
    diff.finish(2000);
}

/// 页号、候选和已提交目标不因检查点损坏而丢下订阅：记日志并从第一页重新搜索。
#[tokio::test]
async fn damaged_checkpoints_restart_the_search() {
    let step = json!({
        "media": {"type": "电影", "title": "星海旅人", "year": "2024", "media_source": "themoviedb", "media_id": "101", "tmdb_id": 101,
                  "names": ["Star Voyager"]},
        "sites": [{"id": 1, "name": "站点1"}],
        "plan": {},
        "replies": {"1:0": {"items": [{"site": 1, "title": "Star.Voyager.2024.1080p", "enclosure": "https://s1.example.org/dl?id=1"}],
                            "attempted": true, "outcome": "success", "raw_count": 1, "has_more": false}},
    });
    let first = json!({"slice_after": 1});
    let mut sliced = step.clone();
    sliced["slice_after"] = first["slice_after"].clone();
    sliced["options"] = json!({"full": true});
    sliced["replies"]["1:0"]["has_more"] = json!(true);
    let (_, good) = run_round(&sliced, None, 1_767_322_800).await;
    let good: Value = serde_json::from_str(&good.unwrap()).unwrap();
    let broken = |change: &dyn Fn(&mut Value)| {
        let mut data = good.clone();
        change(&mut data);
        data.to_string()
    };
    let key = good["candidates"].as_object().unwrap().keys().next();
    let key = key.unwrap().clone();
    let cases = [
        String::new(),
        "{".to_owned(),
        "[]".to_owned(),
        "null".to_owned(),
        broken(&|d| d["collection"] = json!(null)),
        broken(&|d| d["queries"] = json!({})),
        broken(&|d| d["identity"] = json!({})),
        broken(&|d| d["identity"][&key]["meta"] = json!("x")),
        broken(&|d| d["candidates"][&key]["source"] = json!("9:无")),
        broken(&|d| d["candidates"][&key]["page"] = json!("一")),
        broken(&|d| d["keyword_index"] = json!(-1)),
        broken(&|d| d["long_waits"] = json!({"1:x": ["a"]})),
        broken(&|d| d["format"] = json!("3")),
    ];
    for payload in cases {
        let (out, next) = run_round(&step, Some(&payload), 1_767_322_800).await;
        assert_eq!(out["end"], json!({"ended": true}), "{payload}");
        assert_eq!(out["submitted"], json!(["movie"]), "{payload}");
        assert_eq!(next, None);
    }
    // 无法识别的等待时间视为已到，任务不会一直等下去
    let mut waiting = good.clone();
    let source = good["queries"].as_object().unwrap().keys().next().unwrap();
    waiting["retry"][source] = json!("不是时间");
    waiting["long_waits"][source] = json!(["也不是", "busy"]);
    let mut full = step.clone();
    full["options"] = json!({"full": true});
    let (out, _) = run_round(&full, Some(&waiting.to_string()), 1_767_322_800).await;
    assert_eq!(out["submitted"], json!(["movie"]));
}

/// 站点错误里的地址带 passkey，不写进检查点、日志、推迟说明与失败原因。
#[tokio::test]
async fn addresses_in_site_errors_are_not_kept() {
    let error = "请求 https://s1.example.org/rss?passkey=topsecret 失败";
    let failed =
        json!({"items": [], "attempted": true, "outcome": "error", "error": error, "raw_count": 0});
    let mut step = json!({
        "media": {"type": "电影", "title": "星海旅人", "year": "2024", "media_source": "themoviedb", "media_id": "101", "names": ["Star Voyager"]},
        "sites": [{"id": 1, "name": "站点1"}, {"id": 2, "name": "站点2"}],
        "plan": {}, "budget": {},
        "replies": {"1:0": failed, "2:0": failed},
    });
    let (out, _) = run_round(&step, None, 1_767_322_800).await;
    assert!(
        out["end"]["failed"].as_str().unwrap().contains("<地址>"),
        "{out}"
    );
    assert!(!out["checkpoints"].to_string().contains("topsecret"));
    assert!(!out["logs"].to_string().contains("topsecret"));
    step["budget"] = json!({"unavailable": {"1": {"wait_reason": "failing", "retry_at": "2026-01-02T04:00:00+00:00", "failures": 5, "last_error": error}}});
    step["replies"] = json!({"2:0": {"items": [{"site": 2, "title": "Star.Voyager.2024.1080p", "page_url": "https://s2.example.org/d?id=1",
        "enclosure": "https://s2.example.org/dl?id=1&passkey=topsecret", "site_cookie": "topsecret"}], "attempted": true, "outcome": "success", "raw_count": 1, "has_more": true}});
    step["options"] = json!({"full": true});
    step["slice_after"] = json!(2);
    let (out, _) = run_round(&step, None, 1_767_322_800).await;
    assert!(
        out["logs"]
            .to_string()
            .contains("最近一次错误：请求 <地址>"),
        "{}",
        out["logs"]
    );
    for part in ["checkpoints", "logs", "end", "progress"] {
        assert!(
            !out[part].to_string().contains("topsecret"),
            "{part}: {}",
            out[part]
        );
    }
    let keys: BTreeSet<&String> = out["checkpoints"][1]["candidates"]
        .as_object()
        .unwrap()
        .keys()
        .collect();
    assert_eq!(keys.len(), 1);
}

/// 重取下载票据时同页所有候选的标签、促销一起更新：触发重取的和同页其他的都要按新信息重新筛选。
#[tokio::test]
async fn refetched_pages_are_filtered_again() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../contracts/subscribe_search/scan.json"
    );
    let contract: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let scans = contract["scans"].as_array().unwrap();
    let scan = scans
        .iter()
        .find(|scan| scan["name"] == "续搜时重取下载票据");
    let rounds = &scan.unwrap()["rounds"];
    let now = contract["now"].as_i64().unwrap();
    for changed in [None, Some(0), Some(1)] {
        let mut steps = [rounds[0]["step"].clone(), rounds[1]["step"].clone()];
        for step in &mut steps {
            step["plan"]["filter_params"] = json!({"exclude": "HDR10"});
        }
        if let Some(index) = changed {
            steps[1]["replies"]["1:0"]["items"][index]["labels"] = json!(["HDR10+"]);
        }
        let (_, checkpoint) = run_round(&steps[0], None, now).await;
        let (out, _) = run_round(&steps[1], checkpoint.as_deref(), now).await;
        let submitted = out["batches"].to_string();
        for (index, episode) in ["S01E01", "S01E02"].iter().enumerate() {
            assert_eq!(
                submitted.contains(episode),
                changed != Some(index),
                "{changed:?} {episode}：{submitted}"
            );
        }
        assert!(submitted.contains("S01E03"), "{submitted}");
    }
}
