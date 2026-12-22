//! `contracts/search/flows.json`：完整搜索、逐页识别与逐页搜索来源的对拍。

mod support;

use indexmap::IndexMap;
use mp_download::submission::{DownloadContext, TorrentInfo};
use mp_search::SearchSources;
use mp_search::matching::SeasonEpisodes;
use mp_search::ports::WaitReason;
use mp_search::result::{DisambiguationCache, ResultRequest};
use serde_json::{Value, json};
use support::{
    Diff, Stage, contract, dump, filter_params, first, media, strings, targets, torrents,
};

fn seasons(value: &Value) -> Option<SeasonEpisodes> {
    Some(
        value
            .as_object()?
            .iter()
            .map(|(season, episodes)| {
                let episodes = episodes.as_array().unwrap();
                (
                    season.parse().unwrap(),
                    episodes.iter().map(|v| v.as_i64().unwrap()).collect(),
                )
            })
            .collect(),
    )
}

#[tokio::test]
async fn searches() {
    let contract = contract("flows.json");
    let now = contract["now"].as_i64().unwrap();
    let mut diff = Diff::default();
    for scenario in contract["searches"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        let want = &scenario["result"];
        let stage = Stage::new(scenario);
        let chain = stage.chain(now);
        let plan = stage.plan();
        let outcome = if scenario["mode"] == "stream" {
            let mut events = Vec::new();
            let outcome = chain
                .stream(&plan, &mut |event| events.push(Value::Object(event)))
                .await
                .unwrap();
            diff.eq(&format!("{name} events"), &want["events"], &json!(events));
            outcome
        } else {
            chain.run(&plan).await.unwrap()
        };
        let mut eq = |field: &str, got: &Value| {
            diff.eq(&format!("{name} {field}"), &want[field], got);
        };
        eq("contexts", &dump(&outcome.contexts, now));
        eq("candidates", &json!(outcome.candidate_count));
        eq("counts", &json!(outcome.counts));
        eq("recognition_failed", &json!(outcome.recognition_failed));
        eq("calls", &stage.calls());
        eq("progress", &stage.progress());
        if stage.has_budget() {
            let deferrals: Vec<Value> = chain
                .take_budget_deferrals()
                .into_iter()
                .map(|d| json!([d.site_id, d.retry_at, d.wait_reason.map(WaitReason::as_str)]))
                .collect();
            eq("deferrals", &json!(deferrals));
            let failures = chain.take_budget_failures(!outcome.contexts.is_empty());
            eq("failures", &json!(failures));
            assert!(chain.take_budget_failures(false).is_empty());
            assert!(chain.take_budget_deferrals().is_empty());
        }
    }
    diff.finish(350);
}

#[tokio::test]
async fn identify() {
    let contract = contract("flows.json");
    let now = contract["now"].as_i64().unwrap();
    let mut diff = Diff::default();
    for scenario in contract["identify"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        let want = &scenario["result"];
        let stage = Stage::new(scenario);
        let chain = stage.chain(now);
        let media = media(&scenario["media"]).unwrap();
        let targets = targets(&scenario["targets"]);
        let mut cache = IndexMap::new();
        let mut disambiguation = DisambiguationCache::new();
        let mut merged: IndexMap<String, DownloadContext> = IndexMap::new();
        let mut pages = Vec::new();
        for page in scenario["pages"].as_array().unwrap() {
            let (evidence, contexts) = chain
                .identify_page(
                    &torrents(page),
                    &media,
                    &targets,
                    &[],
                    &mut cache,
                    &mut disambiguation,
                )
                .await
                .unwrap();
            let evidence: Vec<Value> = evidence
                .iter()
                .map(|e| json!([e.resource_id, e.targets, e.latest]))
                .collect();
            let dumped: serde_json::Map<String, Value> = contexts
                .iter()
                .map(|(key, context)| (key.clone(), dump([context], now)[0].take()))
                .collect();
            merged.extend(contexts);
            pages.push(json!({
                "evidence": evidence, "contexts": dumped, "disambiguation": disambiguation.len(),
            }));
        }
        diff.eq(&format!("{name} pages"), &want["pages"], &json!(pages));
        if let Some(spec) = scenario.get("filter") {
            let scope = seasons(&spec["seasons"]);
            let groups = strings(&spec["rule_groups"]);
            let candidate_filter = first(spec);
            let kept = chain
                .filter_identified_contexts(
                    merged.into_values().collect(),
                    ResultRequest {
                        media: &media,
                        keyword: None,
                        rule_groups: Some(&groups),
                        season_episodes: scope.as_ref(),
                        custom_words: &[],
                        filter_params: &filter_params(&spec["filter_params"]),
                        candidate_filter: candidate_filter.as_ref(),
                    },
                )
                .await
                .unwrap();
            diff.eq(
                &format!("{name} filtered"),
                &want["filtered"],
                &dump(&kept, now),
            );
        }
        diff.eq(&format!("{name} calls"), &want["calls"], &stage.calls());
        diff.eq(
            &format!("{name} progress"),
            &want["progress"],
            &stage.progress(),
        );
    }
    diff.finish(20);
}

#[tokio::test]
async fn sources() {
    let contract = contract("flows.json");
    let now = contract["now"].as_i64().unwrap();
    let mut diff = Diff::default();
    for scenario in contract["sources"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        let want = &scenario["result"];
        let stage = Stage::new(scenario);
        let mut sources = SearchSources::new(&stage.chain(now), &stage.plan())
            .await
            .unwrap();
        let budget = stage.budget();
        let mut steps = Vec::new();
        for step in scenario["steps"].as_array().unwrap() {
            if step[0] == "add" {
                steps.push(json!(sources.add_keywords(step[1] == true)));
                continue;
            }
            let page = sources
                .fetch(
                    step[1].as_str().unwrap(),
                    step[2].as_i64().unwrap(),
                    budget.as_ref(),
                )
                .await
                .unwrap();
            let seen = &page.observation;
            steps.push(json!({
                "titles": page.torrents.iter().map(TorrentInfo::title).collect::<Vec<_>>(),
                "observation": {
                    "attempted": seen.attempted, "outcome": seen.outcome.as_str(), "error": seen.error,
                    "raw_count": seen.raw_count, "has_more": seen.has_more,
                },
                "retry_at": page.retry_at, "wait_reason": page.wait_reason.map(WaitReason::as_str),
                "unavailable": page.unavailable.map(|e| e.to_string()),
            }));
        }
        let queries: serde_json::Map<String, Value> = sources
            .queries
            .iter()
            .map(|(key, q)| (key.clone(), json!({"site": q.site, "keyword": q.keyword})))
            .collect();
        let pageable: serde_json::Map<String, Value> = sources
            .queries
            .keys()
            .map(|key| (key.clone(), json!(sources.pageable(key))))
            .collect();
        let got = json!({
            "sites": sources.sites.keys().collect::<Vec<_>>(), "scope": sources.season_episodes,
            "keywords": sources.keywords, "queries": queries, "pageable": pageable, "steps": steps,
            "calls": stage.calls(), "progress": stage.progress(),
        });
        for (field, want) in want.as_object().unwrap() {
            diff.eq(&format!("{name} {field}"), want, &got[field]);
        }
        assert!(sources.fetch("9:无", 0, None).await.is_err());
    }
    diff.finish(80);
}
