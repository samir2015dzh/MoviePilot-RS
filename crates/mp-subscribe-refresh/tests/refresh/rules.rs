//! 候选路由、裁剪、识别词、身份复核、站点范围与附加参数的契约回放（`rules.json`）。

use std::collections::BTreeSet;

use mp_download::submission::DownloadContext;
use mp_download::submission::context::TorrentInfo;
use mp_meta::{ParseOptions, ParseOptionsInput, parse_metainfo};
use mp_recognize::MediaInfo;
use mp_subscribe::SubscriptionSnapshot;
use mp_subscribe::candidates::{CandidateGroups, CandidateIndex, recognition_candidates};
use mp_subscribe::matching::{same_media, should_reparse};
use mp_subscribe::selection::SubscribeDefaults;
use serde_json::{Value, json};

use crate::support::{contract, groups};

fn snapshot(raw: &Value) -> SubscriptionSnapshot {
    let text = |name: &str| raw[name].as_str().map(str::to_owned);
    SubscriptionSnapshot {
        id: 1,
        name: "样例".into(),
        state: "R".into(),
        media_type: text("type"),
        media_source: text("media_source"),
        media_id: text("media_id"),
        season: raw["season"].as_i64(),
        custom_words: text("custom_words"),
        sites: raw.get("sites").filter(|sites| !sites.is_null()).cloned(),
        include: text("include"),
        exclude: text("exclude"),
        quality: text("quality"),
        resolution: text("resolution"),
        effect: text("effect"),
        ..SubscriptionSnapshot::default()
    }
}

fn integers(value: &Value) -> Vec<i64> {
    let items = value.as_array().into_iter().flatten();
    items.map(|item| item.as_i64().unwrap()).collect()
}

/// 给每个候选写上它在契约里的位置。
fn labelled(contract: &Value) -> CandidateGroups {
    let mut built = groups(&contract["candidates"], &contract["media"]);
    for (domain, contexts) in &mut built {
        for (position, context) in contexts.iter_mut().enumerate() {
            context.match_reason = Some(json!([domain, position]).to_string());
        }
    }
    built
}

fn label(context: &DownloadContext) -> Value {
    serde_json::from_str(context.match_reason.as_deref().unwrap()).unwrap()
}

#[test]
fn candidates_are_routed_like_python() {
    let contract = contract("rules.json");
    let index = CandidateIndex::new(labelled(&contract));
    for case in contract["routes"].as_array().unwrap() {
        let domains = case["domains"].as_array().unwrap().iter();
        let domains = domains.map(|d| d.as_str().unwrap().to_owned()).collect();
        let sites: BTreeSet<i64> = integers(&case["sites"]).into_iter().collect();
        let routed = index.route(&snapshot(&case["subscribe"]), &domains, &sites);
        let routed: Vec<Value> = routed.iter().map(|(_, context)| label(context)).collect();
        assert_eq!(json!(routed), case["routed"], "{case}");
    }
    for case in contract["selections"].as_array().unwrap() {
        let subscribes = case["subscribes"].as_array().unwrap().iter();
        let subscribes: Vec<_> = subscribes.map(snapshot).collect();
        let kept = recognition_candidates(labelled(&contract), &subscribes);
        let kept = kept.iter().flat_map(|(_, contexts)| contexts);
        let kept: Vec<Value> = kept.map(label).collect();
        assert_eq!(json!(kept), case["kept"], "{}", case["subscribes"]);
    }
}

#[test]
fn custom_words_and_identities_match_python() {
    let contract = contract("rules.json");
    let words = |value: &Value| -> Vec<String> {
        let words = value.as_array().unwrap().iter();
        words
            .map(|word| word.as_str().unwrap().to_owned())
            .collect()
    };
    for case in contract["reparse"].as_array().unwrap() {
        let options = ParseOptions::from_input(ParseOptionsInput {
            global_custom_words: words(&case["shared"]),
            ..ParseOptionsInput::default()
        });
        let title = case["title"].as_str().unwrap();
        let subtitle = case["subtitle"].as_str();
        let torrent = json!({"title": title, "description": subtitle});
        let torrent = TorrentInfo::from_dict(torrent.as_object().unwrap());
        let meta = parse_metainfo(title, subtitle, None, &options);
        assert_eq!(json!(meta.org_string), case["org_string"], "{case}");
        let reparse = should_reparse(&torrent, &meta, &words(&case["words"]), &options);
        assert_eq!(json!(reparse), case["reparse"], "{case}");
    }
    let media = |spec: &Value| MediaInfo::from_dict(spec.as_object().unwrap()).unwrap();
    let torrent = TorrentInfo::from_dict(json!({"title": "样例"}).as_object().unwrap());
    for case in contract["same_media"].as_array().unwrap() {
        let same = same_media(
            &media(&case["target"]),
            &media(&case["candidate"]),
            &torrent,
        );
        assert_eq!(json!(same), case["same"], "{case}");
    }
}

#[test]
fn sites_and_parameters_match_python() {
    let contract = contract("rules.json");
    for case in contract["sites"].as_array().unwrap() {
        let defaults = SubscribeDefaults {
            sites: integers(&case["defaults"]),
            ..SubscribeDefaults::default()
        };
        let scope = defaults.subscription_sites(&snapshot(&json!({"sites": case["sites"]})));
        assert_eq!(json!(scope), case["scope"], "{case}");
    }
    for case in contract["params"].as_array().unwrap() {
        let defaults = SubscribeDefaults {
            params: case["defaults"].clone(),
            ..SubscribeDefaults::default()
        };
        let params = defaults.filter_params(&snapshot(&case["subscribe"]));
        let want = |name: &str| {
            case["params"][name]
                .as_str()
                .filter(|text| !text.is_empty())
        };
        for (name, got) in [
            ("include", &params.include),
            ("exclude", &params.exclude),
            ("quality", &params.quality),
            ("resolution", &params.resolution),
            ("effect", &params.effect),
        ] {
            let got = got.as_deref().filter(|text| !text.is_empty());
            assert_eq!(got, want(name), "{name} {case}");
        }
        assert_eq!(params.size, None);
    }
}

/// 不能识别的站点编号不能让范围放宽成全部站点。
#[test]
fn unreadable_sites_do_not_widen_the_scope() {
    let defaults = SubscribeDefaults::default();
    let scope = defaults.subscription_sites(&snapshot(&json!({"sites": ["x"]})));
    assert_eq!(scope, [-1]);
}
