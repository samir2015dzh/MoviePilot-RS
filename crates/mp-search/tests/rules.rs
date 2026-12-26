//! `contracts/search/rules.json`：分页收集、计划、匹配、流控退避与规则组选择的对拍。

mod support;

use jiff::Timestamp;
use mp_classify::model::Policy;
use mp_download::submission::TorrentInfo;
use mp_meta::{MetaInfo, ParseOptions, parse_metainfo};
use mp_recognize::MediaInfo;
use mp_search::collection::{PageFacts, ResourceEvidence, SearchCollection, SourceCursor};
use mp_search::matching::{
    SeasonEpisodes, match_torrent, requires_identity_disambiguation, same_work_evidence,
};
use mp_search::pagination::build_search_pages;
use mp_search::plan::{
    MediaSearchPlan, keywords, needs_media_details, prepare_media_input, season_episodes,
};
use mp_search::ports::{BudgetUnavailable, Clock};
use mp_search::provider::{SkipNotices, select_indexers, site_keyword, site_rate_limit_backoff};
use mp_search::rules::RuleSet;
use mp_search::site::without_site;
use mp_search::{episode, search_targets};
use serde_json::{Value, json};
use support::{
    Diff, Fixed, contract, media, no_exists, strings, targets, torrent, torrents, wait_reason,
};

fn list<'a>(value: &'a Value, name: &str) -> &'a Vec<Value> {
    value[name].as_array().unwrap()
}

fn index(value: &Value) -> usize {
    usize::try_from(value.as_u64().unwrap()).unwrap()
}

struct Subjects {
    contract: Value,
    medias: Vec<MediaInfo>,
    torrents: Vec<TorrentInfo>,
    metas: Vec<MetaInfo>,
}

fn subjects() -> Subjects {
    let contract = contract("rules.json");
    let torrents = torrents(&contract["torrents"]);
    let options = ParseOptions::default_shared();
    Subjects {
        medias: list(&contract, "medias").iter().filter_map(media).collect(),
        metas: torrents
            .iter()
            .map(|torrent| {
                let title = torrent.title().unwrap_or_default();
                parse_metainfo(&title, torrent.description().as_deref(), None, &options)
            })
            .collect(),
        torrents,
        contract,
    }
}

fn cursor_state(cursor: &SourceCursor) -> Value {
    json!({
        "next_page": cursor.next_page, "exhausted": cursor.exhausted, "failed": cursor.failed,
        "seen": cursor.seen, "closed": cursor.closed, "found": cursor.found,
        "last_request_at": cursor.last_request_at, "refresh_pending": cursor.refresh_pending,
        "head_refresh": cursor.head_refresh, "last_page_signature": cursor.last_page_signature,
        "matched_work": cursor.matched_work, "unmatched_pages": cursor.unmatched_pages,
        "limit_reached": cursor.limit_reached(),
    })
}

fn state(collection: &SearchCollection) -> Value {
    let sources: serde_json::Map<String, Value> = collection
        .sources
        .iter()
        .map(|(key, cursor)| (key.clone(), cursor_state(cursor)))
        .collect();
    json!({
        "sources": sources, "remaining": collection.remaining(), "unreleased": collection.unreleased(),
        "pending": collection.pending(), "released": collection.released, "fallback": collection.fallback,
        "deferred": collection.deferred, "first_pages_ready": collection.first_pages_ready(),
        "ready": [collection.ready(false), collection.ready(true)],
        "active": [collection.active_sources(false), collection.active_sources(true)],
    })
}

fn accept(collection: &mut SearchCollection, step: &Value) -> Value {
    let evidence: Vec<ResourceEvidence> = list(step, "evidence")
        .iter()
        .map(|item| ResourceEvidence {
            resource_id: item[0].as_str().unwrap().to_owned(),
            targets: item[1].is_array().then(|| targets(&item[1])),
            latest: item[2]
                .as_array()
                .unwrap()
                .iter()
                .map(|pair| {
                    (
                        pair[0].as_str().unwrap().to_owned(),
                        pair[1].as_i64().unwrap(),
                    )
                })
                .collect(),
        })
        .collect();
    let remaining = collection.remaining();
    let now = step["now"].as_f64().unwrap();
    let cursor = &mut collection.sources[step["source"].as_str().unwrap()];
    let page = cursor.page_to_request(now);
    let requested = step["page"].as_i64().unwrap();
    assert!(page == requested || page + 1 == requested);
    let facts = PageFacts {
        page: requested,
        exhausted: step["exhausted"] == true,
        now,
        matched_work: step["matched_work"] == true,
        stop_unmatched: step["stop_unmatched"] == true,
    };
    match cursor.accept_page(&facts, &evidence, &remaining) {
        Ok(()) => {
            collection.observe(&evidence);
            Value::Null
        }
        Err(error) => json!(error),
    }
}

#[test]
fn collection() {
    let contract = contract("rules.json");
    let mut diff = Diff::default();
    for (number, case) in list(&contract, "collection").iter().enumerate() {
        let mut collection = SearchCollection::new(targets(&case["targets"]));
        for (at, limit) in list(case, "limits").iter().enumerate() {
            let cursor = SourceCursor {
                page_limit: limit.as_i64(),
                ..SourceCursor::default()
            };
            collection.sources.insert(format!("{at}:k"), cursor);
        }
        for (at, step) in list(case, "steps").iter().enumerate() {
            let label = format!("{number}/{at} {}", step["op"]);
            let chosen = targets(&step["targets"]);
            match step["op"].as_str().unwrap() {
                "accept" => {
                    let error = accept(&mut collection, step);
                    diff.eq(&label, &step["error"], &error);
                }
                "fail" => {
                    let cursor = &mut collection.sources[step["source"].as_str().unwrap()];
                    cursor.cancel_head_refresh();
                    cursor.failed = true;
                }
                "settle" => collection.settle(&chosen),
                "deepen" => collection.deepen(&chosen),
                _ => collection.deferred.extend(chosen),
            }
            diff.eq(&label, &step["state"], &state(&collection));
        }
    }
    diff.finish(1000);
}

#[test]
fn plans() {
    let Subjects {
        contract, medias, ..
    } = subjects();
    let mut diff = Diff::default();
    for case in list(&contract, "episodes") {
        let numbers: Vec<i64> = serde_json::from_value(case["numbers"].clone()).unwrap();
        let label = format!("集号 {numbers:?}");
        diff.eq(
            &label,
            &case["ranges"],
            &json!(episode::format_ranges(&numbers)),
        );
        if !numbers.is_empty() {
            diff.eq(
                &label,
                &case["compact"],
                &json!(episode::compact_numbers(&numbers)),
            );
        }
    }
    let options = ParseOptions::default_shared();
    for case in list(&contract, "keywords") {
        let media = &medias[index(&case["media"])];
        let limit = case["limit"].as_i64().unwrap();
        let label = format!("名称 {} {limit}", case["media"]);
        let names = keywords(media, case["keyword"].as_str(), limit);
        diff.eq(&label, &case["names"], &json!(names));
        diff.eq(&label, &case["details"], &json!(needs_media_details(media)));
        let mut prepared = media.clone();
        prepare_media_input(&mut prepared, &options);
        let got = json!([prepared.get("title"), prepared.get("season")]);
        diff.eq(&label, &case["prepared"], &got);
    }
    for case in list(&contract, "plans") {
        let label = format!("范围 {} {}", case["media"], case["no_exists"]);
        let plan = MediaSearchPlan {
            media: medias[index(&case["media"])].clone(),
            no_exists: no_exists(&case["no_exists"]),
            ..MediaSearchPlan::default()
        };
        let scope = season_episodes(&plan.media, plan.no_exists.as_ref());
        diff.eq(&label, &case["scope"], &json!(scope));
        diff.eq(&label, &case["targets"], &json!(search_targets(&plan)));
    }
    for case in list(&contract, "pages") {
        let pages = build_search_pages(
            case["page"].as_i64().unwrap(),
            case["count"].as_i64().unwrap(),
        );
        diff.eq("页码", &case["pages"], &json!(pages));
    }
    diff.finish(400);
}

#[test]
fn matching() {
    let Subjects {
        contract,
        medias,
        torrents,
        metas,
    } = subjects();
    let mut diff = Diff::default();
    let scopes = list(&contract["match"], "scopes")
        .iter()
        .map(|scope| serde_json::from_value::<Option<SeasonEpisodes>>(scope.clone()).unwrap());
    for (scope, results) in scopes.zip(list(&contract["match"], "results")) {
        for (at, media) in medias.iter().enumerate() {
            for (number, (torrent, meta)) in torrents.iter().zip(&metas).enumerate() {
                let label = format!("匹配 {scope:?} {at} {number} {:?}", torrent.title());
                let got = match_torrent(media, meta, torrent, scope.as_ref());
                diff.eq(&label, &results[at][number], &json!(got));
            }
        }
    }
    for (at, media) in medias.iter().enumerate() {
        for (number, meta) in metas.iter().enumerate() {
            diff.eq(
                &format!("消歧 {at} {number}"),
                &contract["disambiguation"][at][number],
                &json!(requires_identity_disambiguation(media, meta)),
            );
        }
    }
    let same = &contract["same_work"];
    let mut cross_source = 0;
    for (a, target) in medias.iter().enumerate() {
        for (b, candidate) in medias.iter().enumerate() {
            for (at, number) in list(same, "torrents").iter().enumerate() {
                let (matched, reason) =
                    same_work_evidence(target, candidate, &metas[index(number)]);
                // 官方版 v3.3.6 起：资源没标年份、两边来源不同时，首播年份不同不能证明是另一部作品。
                // 本契约里来源不同又走到年份比较的作品，都没有可比较的媒体编号。
                let recorded = &same["results"][a][b][at];
                let source = |media: &MediaInfo| media.identity().map(|(source, _)| source);
                let undecided = metas[index(number)].year.is_none()
                    && recorded[0] == json!(false)
                    && recorded[1].as_str().unwrap().ends_with("首播年份不同")
                    && matches!((source(target), source(candidate)), (Some(a), Some(b)) if a != b);
                let expected = if undecided {
                    cross_source += 1;
                    json!([
                        true,
                        "资源未标年份且缺少可比较的媒体编号，跨来源首播年份不能证明资源属于另一作品"
                    ])
                } else {
                    recorded.clone()
                };
                diff.eq(
                    &format!("同一作品 {a} {b} {number}"),
                    &expected,
                    &json!([matched, reason]),
                );
            }
        }
    }
    assert!(cross_source > 0);
    diff.finish(4000);
}

#[test]
fn site_rules() {
    let Subjects {
        contract, medias, ..
    } = subjects();
    let mut diff = Diff::default();
    for case in list(&contract, "site_keyword") {
        let media = case["media"]
            .as_u64()
            .map(|_| &medias[index(&case["media"])]);
        let keyword = case["keyword"].as_str().unwrap();
        let actual = site_keyword(&case["site"], keyword, media);
        diff.eq(&format!("关键词 {case}"), &case["actual"], &json!(actual));
    }
    for case in list(&contract, "select") {
        let chosen = select_indexers(list(case, "sites").clone(), list(case, "selected"));
        let ids: Vec<&Value> = chosen
            .iter()
            .map(|site| site.get("id").unwrap_or(&Value::Null))
            .collect();
        diff.eq(
            &format!("站点 {}", case["selected"]),
            &case["ids"],
            &json!(ids),
        );
    }
    let clock = Fixed(Timestamp::from_second(contract["now"].as_i64().unwrap()).unwrap());
    for case in list(&contract, "backoff") {
        let wait = site_rate_limit_backoff(
            &case["site"],
            case["error"].as_str(),
            case["cooldown"].as_f64().unwrap(),
            clock.now(),
            &clock.tz(),
        );
        diff.eq(
            &format!("退避 {} {}", case["site"], case["error"]),
            &case["wait"],
            &json!(wait),
        );
    }
    let notices = SkipNotices::default();
    for case in list(&contract, "skipped") {
        let error = BudgetUnavailable {
            site_id: case["site_id"].as_i64().unwrap(),
            retry_at: String::new(),
            wait_reason: wait_reason(&case["wait_reason"]),
            consecutive_failures: case["failures"].as_i64().unwrap(),
            last_error: case["last_error"].as_str().map(str::to_owned),
        };
        let now = Timestamp::from_second(case["now"].as_i64().unwrap()).unwrap();
        let subject = case["subject"].as_str().unwrap();
        let (info, warning) = notices.messages(&case["site"], &error, subject, now);
        let mut logs = vec![json!(["info", info])];
        logs.extend(warning.map(|warning| json!(["warning", warning])));
        diff.eq(&format!("跳过 {case}"), &case["logs"], &json!(logs));
    }
    for case in list(&contract, "remove_site") {
        let written: Vec<Value> = without_site(&case["selected"], &case["site_id"])
            .into_iter()
            .collect();
        diff.eq(
            &format!("删除站点 {} {}", case["selected"], case["site_id"]),
            &case["written"],
            &json!(written),
        );
    }
    diff.finish(300);
}

#[test]
fn rule_groups() {
    let contract = contract("rules.json");
    let spec = &contract["rule_groups"];
    let torrents: Vec<TorrentInfo> = list(spec, "torrents").iter().map(torrent).collect();
    let options = ParseOptions::default_shared();
    let mut diff = Diff::default();
    for active in [false, true] {
        let policy: Option<Policy> =
            active.then(|| serde_json::from_value(spec["policy"].clone()).unwrap());
        let rules = RuleSet::new(&spec["groups"], &spec["rules"], policy);
        for case in list(spec, "cases") {
            if case["policy"] != active {
                continue;
            }
            let media = media(&spec["subjects"][case["subject"].as_str().unwrap()]);
            let names = strings(&case["names"]);
            let got = match rules.filter(&names, &torrents, media.as_ref(), &options) {
                Ok(Some(kept)) => json!(kept),
                Ok(None) => (0..torrents.len()).map(|at| json!([at, 0])).collect(),
                Err(_) => json!({"error": "ValueError"}),
            };
            diff.eq(
                &format!("规则组 {active} {} {names:?}", case["subject"]),
                &case["kept"],
                &got,
            );
        }
    }
    diff.finish(128);
}
