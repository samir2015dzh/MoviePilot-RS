//! 对照 `contracts/qbittorrent/units.json` 中 Python 纯函数的样例。

mod common;

use common::{json_equal, load_contract};
use mp_downloader::config::{DownloaderConf, normalize_path, normalize_return_path, parse_address};
use mp_downloader::model::TorrentQueryStatus;
use mp_downloader::pyfmt::{SizeInput, format_compact_size, format_duration};
use mp_downloader::qbittorrent::cookie::build_site_cookies;
use mp_downloader::qbittorrent::{normalize_torrent_state, parse_add_torrent_response};
use serde_json::{Value, json};

fn cases<'a>(contract: &'a Value, key: &str) -> &'a [Value] {
    let items = contract[key].as_array().unwrap();
    assert!(!items.is_empty(), "{key} 没有样例");
    items
}

fn check(key: &str, case: &Value, actual: Result<Value, &str>) {
    match (actual, case.get("raised")) {
        (Ok(value), None) => assert!(
            json_equal(&value, &case["result"]),
            "{key} 样例 {case} 不一致：实际 {value}"
        ),
        (Err(class), Some(expected)) => assert_eq!(expected, class, "{key} 样例 {case} 异常不一致"),
        (actual, _) => panic!("{key} 样例 {case} 不一致：实际 {actual:?}"),
    }
}

#[test]
fn matches_python_pure_functions() {
    let contract = load_contract("units.json");

    for case in cases(&contract, "parse_address") {
        let actual = parse_address(case["input"].as_str().unwrap(), true)
            .map(|(host, port)| json!([host, port.map(|p| p.to_string().parse::<i64>().unwrap())]))
            .map_err(|_| "ValueError");
        check("parse_address", case, actual);
    }

    for case in cases(&contract, "site_cookies") {
        let actual = build_site_cookies(
            case["url"].as_str().unwrap(),
            case["cookie"].as_str().unwrap(),
        )
        .map(Value::Array)
        .map_err(|_| "CookieError");
        check("site_cookies", case, actual);
    }

    for case in cases(&contract, "normalize_torrent_state") {
        let input = Some(&case["input"]).filter(|v| !v.is_null());
        check(
            "normalize_torrent_state",
            case,
            Ok(json!(normalize_torrent_state(input))),
        );
    }

    for case in cases(&contract, "normalize_query_status") {
        let status = TorrentQueryStatus::normalize(case["input"].as_str());
        check("normalize_query_status", case, Ok(json!(status.as_str())));
    }

    for key in ["normalize_path", "normalize_return_path"] {
        for case in cases(&contract, key) {
            let conf =
                DownloaderConf::from_value(&json!({"path_mapping": case["path_mapping"]})).unwrap();
            let path = case["path"].as_str().unwrap();
            let actual = if key == "normalize_path" {
                normalize_path(path, Some(&conf))
            } else {
                normalize_return_path(path, Some(&conf))
            };
            check(key, case, Ok(json!(actual)));
        }
    }

    for case in cases(&contract, "format_compact_size") {
        let actual = format_compact_size(&SizeInput::from_value(Some(&case["input"])));
        check("format_compact_size", case, Ok(json!(actual)));
    }

    for case in cases(&contract, "format_duration") {
        let actual = format_duration(case["input"].as_f64().unwrap());
        check("format_duration", case, Ok(json!(actual)));
    }

    for case in cases(&contract, "parse_add_torrent_response") {
        let actual = parse_add_torrent_response(&case["input"])
            .map(|(ok, ids)| json!([ok, ids]))
            .map_err(|_| "TypeError");
        check("parse_add_torrent_response", case, actual);
    }
}
