//! 资源排序与种子纯规则契约（`contracts/sort/cases.json`）全量零差异对拍测试。
//!
//! 逐条比对由真实 Python 后端导出的全部 4 组契约用例：
//! - `sort_cases`（7 组：`TorrentHelper.sort_torrents` 与 `sort_group_torrents`）
//! - `free_string_cases`（19 组：`TorrentInfo.get_free_string`）
//! - `pub_minutes_cases`（11 组：`TorrentInfo.pub_minutes`，固定本地时钟）
//! - `match_season_episodes_cases`（13 组：`TorrentHelper.match_season_episodes`）

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use jiff::civil::DateTime;
use mp_filter::{
    SortContext, SortMediaInfo, TorrentSnapshot, match_season_episodes, sort_group_torrents,
    sort_torrents,
};
use mp_meta::{MediaType, MetaInfo};
use serde_json::Value;

fn load_sort_contract() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/sort/cases.json");
    let raw = fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("读取排序契约失败 {}: {err}", path.display()));
    serde_json::from_str(&raw)
        .unwrap_or_else(|err| panic!("解析排序契约 JSON 失败 {}: {err}", path.display()))
}

fn parse_meta(val: &Value) -> Option<MetaInfo> {
    let obj = val.as_object()?;
    let mut meta = MetaInfo::default();
    if let Some(mtype) = obj.get("type").and_then(Value::as_str) {
        meta.media_type = MediaType::from_zh(mtype).unwrap_or(MediaType::Unknown);
    }
    meta.cn_name = obj
        .get("cn_name")
        .and_then(Value::as_str)
        .map(str::to_string);
    meta.en_name = obj
        .get("en_name")
        .and_then(Value::as_str)
        .map(str::to_string);
    meta.begin_season = obj.get("begin_season").and_then(Value::as_i64);
    meta.end_season = obj.get("end_season").and_then(Value::as_i64);
    meta.begin_episode = obj.get("begin_episode").and_then(Value::as_i64);
    meta.end_episode = obj.get("end_episode").and_then(Value::as_i64);
    if let Some(explicit) = obj.get("explicit_episodes").and_then(Value::as_array) {
        let eps: Vec<i64> = explicit.iter().filter_map(Value::as_i64).collect();
        meta.set_episode_list(&eps);
    }
    Some(meta)
}

fn parse_media(val: &Value) -> Option<SortMediaInfo> {
    let obj = val.as_object()?;
    let media_type = obj
        .get("type")
        .and_then(Value::as_str)
        .and_then(MediaType::from_zh)
        .unwrap_or(MediaType::Unknown);
    Some(SortMediaInfo {
        title: obj.get("title").and_then(Value::as_str).map(str::to_string),
        year: obj.get("year").and_then(Value::as_str).map(str::to_string),
        media_type,
    })
}

fn parse_torrent(val: &Value) -> Option<TorrentSnapshot> {
    let obj = val.as_object()?;
    Some(TorrentSnapshot {
        site_name: obj
            .get("site_name")
            .and_then(Value::as_str)
            .map(str::to_string),
        site_order: obj.get("site_order").and_then(Value::as_i64).unwrap_or(0),
        title: obj.get("title").and_then(Value::as_str).map(str::to_string),
        description: obj
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_string),
        seeders: obj.get("seeders").and_then(Value::as_i64).unwrap_or(0),
        pri_order: obj.get("pri_order").and_then(Value::as_i64).unwrap_or(0),
        uploadvolumefactor: obj.get("uploadvolumefactor").and_then(Value::as_f64),
        downloadvolumefactor: obj.get("downloadvolumefactor").and_then(Value::as_f64),
        pubdate: obj
            .get("pubdate")
            .and_then(Value::as_str)
            .map(str::to_string),
        ..TorrentSnapshot::default()
    })
}

#[test]
fn contract_sort_torrents_and_group_dedup_zero_diff() {
    let doc = load_sort_contract();
    let cases = doc["sort_cases"].as_array().expect("sort_cases array");
    assert_eq!(cases.len(), 7);

    for case in cases {
        let name = case["name"].as_str().expect("case name");
        let priority_rule: Option<Vec<String>> = case["priority_rule"].as_array().map(|arr| {
            arr.iter()
                .map(|item| item.as_str().expect("rule str").to_string())
                .collect()
        });
        let site_uploads: HashMap<String, i64> = case["site_uploads"]
            .as_object()
            .expect("site_uploads object")
            .iter()
            .map(|(k, v)| (k.clone(), v.as_i64().expect("upload i64")))
            .collect();

        let contexts: Vec<SortContext<String>> = case["items"]
            .as_array()
            .expect("items array")
            .iter()
            .map(|item| SortContext {
                payload: item["id"].as_str().expect("item id").to_string(),
                meta_info: item.get("meta").and_then(parse_meta),
                media_info: item.get("media").and_then(parse_media),
                torrent_info: item.get("torrent").and_then(parse_torrent),
            })
            .collect();

        let expected_sorted: Vec<String> = case["sorted_ids"]
            .as_array()
            .expect("sorted_ids")
            .iter()
            .map(|v| v.as_str().expect("id").to_string())
            .collect();
        let expected_grouped: Vec<String> = case["grouped_ids"]
            .as_array()
            .expect("grouped_ids")
            .iter()
            .map(|v| v.as_str().expect("id").to_string())
            .collect();

        let actual_sorted: Vec<String> =
            sort_torrents(&contexts, priority_rule.as_deref(), &site_uploads)
                .into_iter()
                .map(|c| c.payload)
                .collect();
        let actual_grouped: Vec<String> =
            sort_group_torrents(&contexts, priority_rule.as_deref(), &site_uploads)
                .into_iter()
                .map(|c| c.payload)
                .collect();

        assert_eq!(
            actual_sorted, expected_sorted,
            "sort_torrents mismatch: {name}"
        );
        assert_eq!(
            actual_grouped, expected_grouped,
            "sort_group_torrents mismatch: {name}"
        );
    }
}

#[test]
fn contract_get_free_string_zero_diff() {
    let doc = load_sort_contract();
    let cases = doc["free_string_cases"]
        .as_array()
        .expect("free_string_cases array");
    assert_eq!(cases.len(), 19);

    for case in cases {
        let upload = case["upload"].as_f64();
        let download = case["download"].as_f64();
        let expected = case["result"].as_str().expect("result str");
        let actual = TorrentSnapshot::get_free_string(upload, download);
        assert_eq!(
            actual, expected,
            "get_free_string({upload:?}, {download:?}) mismatch"
        );
    }
}

#[test]
fn contract_pub_minutes_zero_diff() {
    let doc = load_sort_contract();
    let cases = doc["pub_minutes_cases"]
        .as_array()
        .expect("pub_minutes_cases array");
    assert_eq!(cases.len(), 11);

    for case in cases {
        let pubdate = case["pubdate"].as_str().map(str::to_string);
        let now_str = case["now"].as_str().expect("now str");
        let now = DateTime::strptime("%Y-%m-%d %H:%M:%S", now_str).expect("valid now");
        let expected = case["result"].as_f64().expect("result f64");
        let torrent = TorrentSnapshot {
            pubdate: pubdate.clone(),
            ..TorrentSnapshot::default()
        };
        let actual = torrent.pub_minutes_at(now);
        assert!(
            (actual - expected).abs() < f64::EPSILON,
            "pub_minutes({pubdate:?} @ {now_str}): actual={actual} != expected={expected}"
        );
    }
}

#[test]
fn contract_match_season_episodes_zero_diff() {
    let doc = load_sort_contract();
    let cases = doc["match_season_episodes_cases"]
        .as_array()
        .expect("match_season_episodes_cases array");
    assert_eq!(cases.len(), 13);

    for case in cases {
        let name = case["name"].as_str().expect("name");
        let meta = parse_meta(&case["meta"]).expect("meta");
        let season_episodes: HashMap<i64, Vec<i64>> = case["season_episodes"]
            .as_object()
            .expect("season_episodes object")
            .iter()
            .map(|(season, eps)| {
                let season_num = season.parse::<i64>().expect("season i64");
                let ep_list = eps
                    .as_array()
                    .expect("episodes array")
                    .iter()
                    .map(|v| v.as_i64().expect("ep i64"))
                    .collect();
                (season_num, ep_list)
            })
            .collect();
        let expected = case["matched"].as_bool().expect("matched bool");
        let actual = match_season_episodes(&meta, &season_episodes);
        assert_eq!(actual, expected, "match_season_episodes mismatch: {name}");
    }
}
