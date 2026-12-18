//! 回放 `contracts/torrent/rules.json`：种子解析、哈希、资源身份、限流识别、确认页、选集与已有任务决策。

use std::collections::BTreeSet;

use data_encoding::BASE64;
use mp_meta::{ParseOptions, parse_metainfo};
use mp_torrent::confirmation::{is_download_confirmation, parse_download_confirmation};
use mp_torrent::domain::{
    ConfirmedSelection, DownloadTaskAction, EpisodeSelection, ExistingTaskFile,
    ExistingTaskRejection, ExistingTaskSnapshot, ExistingTaskState, FileIndex, SelectionRules,
    confirmed_target_files, decide_existing_task, episode_selection_for_context,
    select_episode_files, select_torrent_files,
};
use mp_torrent::identity::{ResourceRef, is_expiring_download_url, resource_identity};
use mp_torrent::parse::{download_hashes, download_hashes_text, is_magnet_link, torrent_file_info};
use mp_torrent::ratelimit::{rate_limit_cooldown, torrent_rate_limit_error};
use mp_torrent::resource::{
    credential_origin, indirect_torrent_cache_key, resolve_site_user_agent,
};
use mp_torrent::transport::TorrentResponse;
use serde_json::{Value, json};

fn corpus() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../contracts/torrent/rules.json"
    );
    serde_json::from_str(&std::fs::read_to_string(path).expect("读取 rules.json"))
        .expect("解析 rules.json")
}

fn cases<'a>(doc: &'a Value, key: &str) -> &'a Vec<Value> {
    let items = doc[key].as_array().expect("用例数组");
    assert_eq!(
        doc["meta"]["counts"][key].as_u64(),
        Some(items.len() as u64),
        "{key} 数量与 meta 不符"
    );
    items
}

fn opt_str(value: &Value) -> Option<&str> {
    value.as_str()
}

fn b64(value: &Value) -> Vec<u8> {
    BASE64
        .decode(value.as_str().expect("base64").as_bytes())
        .expect("base64 解码")
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .expect("字符串数组")
        .iter()
        .map(|v| v.as_str().expect("字符串").to_owned())
        .collect()
}

fn ints(value: &Value) -> BTreeSet<i64> {
    value
        .as_array()
        .expect("整数数组")
        .iter()
        .map(|v| v.as_i64().expect("整数"))
        .collect()
}

fn indexes(value: &Value) -> Vec<FileIndex> {
    value
        .as_array()
        .expect("索引数组")
        .iter()
        .map(|v| v.as_u64().expect("索引"))
        .collect()
}

fn resource(value: &Value) -> ResourceRef {
    let text = |key: &str| match &value[key] {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    };
    ResourceRef {
        site: value["site"].as_i64(),
        site_name: text("site_name"),
        torrent_id: text("torrent_id"),
        info_hash: text("info_hash"),
        page_url: text("page_url"),
        enclosure: text("enclosure"),
    }
}

fn selection(value: &Value) -> Option<EpisodeSelection> {
    if value.is_null() {
        return None;
    }
    Some(EpisodeSelection {
        season: value["season"].as_i64().expect("season"),
        source_season: value["source_season"].as_i64(),
        episode_map: value["episode_map"]
            .as_array()
            .map(|pairs| {
                pairs
                    .iter()
                    .map(|p| (p[0].as_i64().unwrap(), p[1].as_i64().unwrap()))
                    .collect()
            })
            .unwrap_or_default(),
    })
}

fn selection_json(selection: Option<&EpisodeSelection>) -> Value {
    selection.map_or(Value::Null, |s| {
        json!({
            "season": s.season,
            "source_season": s.source_season,
            "episode_map": s.episode_map.iter().map(|(a, b)| json!([a, b])).collect::<Vec<_>>(),
        })
    })
}

fn named_files(value: &Value) -> Vec<(FileIndex, String)> {
    value
        .as_array()
        .expect("文件数组")
        .iter()
        .map(|f| (f[0].as_u64().unwrap(), f[1].as_str().unwrap().to_owned()))
        .collect()
}

#[test]
fn parse_cases() {
    let doc = corpus();
    for case in cases(&doc, "parse_cases") {
        let name = case["name"].as_str().unwrap();
        let content = b64(&case["content"]);
        let (folder, files) = torrent_file_info(&content);
        assert_eq!(folder, case["folder"].as_str().unwrap(), "{name} 目录");
        assert_eq!(files, strings(&case["files"]), "{name} 文件清单");
        let hashes: Vec<String> = download_hashes(&content).into_iter().collect();
        assert_eq!(hashes, strings(&case["hashes"]), "{name} 哈希");
        assert_eq!(
            is_magnet_link(&content),
            case["magnet"].as_bool().unwrap(),
            "{name} 磁力"
        );
    }
}

#[test]
fn hash_text_cases() {
    let doc = corpus();
    for case in cases(&doc, "hash_text_cases") {
        let text = case["text"].as_str().unwrap();
        let hashes: Vec<String> = download_hashes_text(text).into_iter().collect();
        assert_eq!(hashes, strings(&case["hashes"]), "{text}");
        assert_eq!(
            is_magnet_link(text.as_bytes()),
            case["magnet"].as_bool().unwrap(),
            "{text}"
        );
    }
}

#[test]
fn identity_cases() {
    let doc = corpus();
    for case in cases(&doc, "identity_cases") {
        let actual = resource_identity(&resource(&case["torrent"])).map(|(a, b)| json!([a, b]));
        assert_eq!(
            actual.unwrap_or(Value::Null),
            case["identity"],
            "{}",
            case["torrent"]
        );
    }
}

#[test]
fn expiring_cases() {
    let doc = corpus();
    for case in cases(&doc, "expiring_cases") {
        assert_eq!(
            is_expiring_download_url(opt_str(&case["url"])),
            case["expiring"].as_bool().unwrap(),
            "{}",
            case["url"]
        );
    }
}

#[test]
fn cooldown_cases() {
    let doc = corpus();
    for case in cases(&doc, "cooldown_cases") {
        assert_eq!(
            rate_limit_cooldown(opt_str(&case["message"])),
            case["seconds"].as_u64(),
            "{}",
            case["message"]
        );
    }
}

#[test]
fn rate_limit_cases() {
    let doc = corpus();
    for case in cases(&doc, "rate_limit_cases") {
        let response = TorrentResponse {
            status: u16::try_from(case["status"].as_u64().unwrap()).unwrap(),
            headers: Vec::new(),
            content: b64(&case["content"]),
            text: case["text"].as_str().unwrap().to_owned(),
            reason: String::new(),
        };
        assert_eq!(
            torrent_rate_limit_error(Some(&response)).as_deref(),
            opt_str(&case["error"]),
            "{}",
            case["text"]
        );
    }
    assert_eq!(torrent_rate_limit_error(None), None);
}

#[test]
fn confirmation_cases() {
    let doc = corpus();
    for case in cases(&doc, "confirmation_cases") {
        let name = case["name"].as_str().unwrap();
        let text = case["text"].as_str().unwrap();
        let url = case["url"].as_str().unwrap();
        assert_eq!(
            is_download_confirmation(text.as_bytes()),
            case["detected"].as_bool().unwrap(),
            "{name} 识别"
        );
        let parsed = parse_download_confirmation(text, url).expect("地址拼接");
        let actual = parsed.map_or(Value::Null, |c| {
            json!({
                "action": c.action,
                "data": c.data.iter().map(|(k, v)| json!([k, v])).collect::<Vec<_>>(),
            })
        });
        assert_eq!(actual, case["result"], "{name} 表单");
    }
}

#[test]
fn user_agent_cases() {
    let doc = corpus();
    for case in cases(&doc, "user_agent_cases") {
        assert_eq!(
            resolve_site_user_agent(
                opt_str(&case["site_ua"]),
                opt_str(&case["configured_ua"]),
                case["default_ua"].as_str().unwrap(),
                opt_str(&case["host_default_ua"]),
            ),
            case["result"].as_str().unwrap(),
            "{case}"
        );
    }
}

#[test]
fn origin_cases() {
    let doc = corpus();
    for case in cases(&doc, "origin_cases") {
        let actual = credential_origin(opt_str(&case["url"])).map(|(s, h, p)| json!([s, h, p]));
        assert_eq!(
            actual.unwrap_or(Value::Null),
            case["origin"],
            "{}",
            case["url"]
        );
    }
}

#[test]
fn indirect_key_cases() {
    let doc = corpus();
    for case in cases(&doc, "indirect_key_cases") {
        let torrent = &case["torrent"];
        let identity = resource_identity(&resource(torrent));
        let key = indirect_torrent_cache_key(
            identity.as_ref(),
            torrent["enclosure"].as_str().unwrap_or(""),
            opt_str(&torrent["site_cookie"]),
        );
        assert_eq!(key.as_deref(), opt_str(&case["key"]), "{torrent}");
    }
}

#[test]
fn episode_selection_cases() {
    let doc = corpus();
    let options = ParseOptions::default();
    for case in cases(&doc, "episode_selection_cases") {
        let meta = parse_metainfo(
            case["meta_title"].as_str().unwrap(),
            opt_str(&case["meta_subtitle"]),
            None,
            &options,
        );
        let torrent = opt_str(&case["torrent_title"])
            .map(|title| (title, opt_str(&case["torrent_description"])));
        let actual = episode_selection_for_context(Some(&meta), torrent, &options);
        assert_eq!(selection_json(actual.as_ref()), case["result"], "{case}");
    }
}

#[test]
fn select_cases() {
    let doc = corpus();
    let options = ParseOptions::default();
    for case in cases(&doc, "select_cases") {
        let name = case["name"].as_str().unwrap();
        let extensions = strings(&case["media_extensions"]);
        let episode_selection = selection(&case["episode_selection"]);
        let rules = SelectionRules {
            media_extensions: &extensions,
            custom_words: opt_str(&case["custom_words"]),
            episode_selection: episode_selection.as_ref(),
            options: &options,
        };
        let result = select_torrent_files(
            &named_files(&case["files"]),
            &ints(&case["episodes"]),
            &rules,
            case["allow_single_fallback"].as_bool().unwrap(),
        );
        assert_eq!(result.wanted, indexes(&case["wanted"]), "{name} wanted");
        assert_eq!(
            result.unwanted,
            indexes(&case["unwanted"]),
            "{name} unwanted"
        );
        assert_eq!(result.matched, ints(&case["matched"]), "{name} matched");
    }
}

#[test]
fn episode_file_cases() {
    let doc = corpus();
    for case in cases(&doc, "episode_file_cases") {
        let name = case["name"].as_str().unwrap();
        let files: Vec<(FileIndex, BTreeSet<i64>, bool)> = case["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| (f[0].as_u64().unwrap(), ints(&f[1]), f[2].as_bool().unwrap()))
            .collect();
        let excluded: Option<BTreeSet<FileIndex>> = case["excluded"]
            .as_array()
            .map(|_| indexes(&case["excluded"]).into_iter().collect());
        let result = select_episode_files(
            &files,
            &ints(&case["episodes"]),
            excluded.as_ref(),
            case["allow_single_fallback"].as_bool().unwrap(),
        );
        assert_eq!(result.wanted, indexes(&case["wanted"]), "{name} wanted");
        assert_eq!(
            result.unwanted,
            indexes(&case["unwanted"]),
            "{name} unwanted"
        );
        assert_eq!(result.matched, ints(&case["matched"]), "{name} matched");
    }
}

#[test]
fn note_cases() {
    let doc = corpus();
    for case in cases(&doc, "note_cases") {
        let record = ConfirmedSelection::from_note(&case["note"]);
        let downloaders: Vec<Value> = record
            .downloaders
            .iter()
            .map(|(name, files)| json!([name, files.iter().collect::<Vec<_>>()]))
            .collect();
        assert_eq!(
            Value::Array(downloaders),
            case["downloaders"],
            "{}",
            case["note"]
        );
        assert_eq!(record.to_note(), case["to_note"], "{}", case["note"]);
    }
}

#[test]
fn record_ops() {
    let doc = corpus();
    let mut record = ConfirmedSelection::default();
    for op in cases(&doc, "record_ops") {
        let files: BTreeSet<FileIndex> = indexes(&op["files"]).into_iter().collect();
        record = record.record(
            op["downloader"].as_str().unwrap(),
            &files,
            op["replace"].as_bool().unwrap(),
        );
        assert_eq!(record.to_note(), op["to_note"], "{op}");
        for downloader in ["qb", "tr"] {
            let expected: BTreeSet<FileIndex> = indexes(&op[downloader]).into_iter().collect();
            assert_eq!(record.files_for(downloader), expected, "{op} {downloader}");
        }
    }
}

fn task_state(value: &str) -> ExistingTaskState {
    match value {
        "running" => ExistingTaskState::Running,
        "paused" => ExistingTaskState::Paused,
        "error" => ExistingTaskState::Error,
        "unknown" => ExistingTaskState::Unknown,
        other => panic!("未知状态 {other}"),
    }
}

#[test]
fn decision_cases() {
    let doc = corpus();
    let options = ParseOptions::default();
    for case in cases(&doc, "decision_cases") {
        let name = case["name"].as_str().unwrap();
        let snapshot = ExistingTaskSnapshot {
            files: case["files"]
                .as_array()
                .unwrap()
                .iter()
                .map(|f| ExistingTaskFile {
                    file_id: f[0].as_u64().unwrap(),
                    name: f[1].as_str().unwrap().to_owned(),
                    wanted: f[2].as_bool().unwrap(),
                    completed: f[3].as_bool().unwrap(),
                })
                .collect(),
            state: task_state(case["state"].as_str().unwrap()),
        };
        let extensions = strings(&case["media_extensions"]);
        let episode_selection = selection(&case["episode_selection"]);
        let rules = SelectionRules {
            media_extensions: &extensions,
            custom_words: None,
            episode_selection: episode_selection.as_ref(),
            options: &options,
        };
        let episodes = case["episodes"].as_array().map(|_| ints(&case["episodes"]));
        let confirmed: Option<BTreeSet<FileIndex>> = case["confirmed"]
            .as_array()
            .map(|_| indexes(&case["confirmed"]).into_iter().collect());
        let decision = decide_existing_task(
            &snapshot,
            episodes.as_ref(),
            confirmed.as_ref(),
            &rules,
            case["user_specified"].as_bool().unwrap(),
        );
        assert_eq!(
            decision.action.map(DownloadTaskAction::as_str),
            opt_str(&case["action"]),
            "{name} action"
        );
        assert_eq!(
            decision.rejection.map(ExistingTaskRejection::as_str),
            opt_str(&case["rejection"]),
            "{name} rejection"
        );
        assert_eq!(
            decision.detail,
            case["detail"].as_str().unwrap(),
            "{name} detail"
        );
        assert_eq!(decision.enable, indexes(&case["enable"]), "{name} enable");
        assert_eq!(
            decision.required,
            indexes(&case["required"]),
            "{name} required"
        );
        assert_eq!(
            decision.resume,
            case["resume"].as_bool().unwrap(),
            "{name} resume"
        );
    }
}

#[test]
fn target_cases() {
    let doc = corpus();
    let options = ParseOptions::default();
    for case in cases(&doc, "target_cases") {
        let extensions = strings(&case["media_extensions"]);
        let rules = SelectionRules {
            media_extensions: &extensions,
            custom_words: None,
            episode_selection: None,
            options: &options,
        };
        let episodes = case["episodes"].as_array().map(|_| ints(&case["episodes"]));
        let result = confirmed_target_files(
            &named_files(&case["files"]),
            episodes.as_ref(),
            &rules,
            case["new_task"].as_bool().unwrap(),
        );
        let expected: BTreeSet<FileIndex> = indexes(&case["result"]).into_iter().collect();
        assert_eq!(result, expected, "{}", case["name"]);
    }
}
