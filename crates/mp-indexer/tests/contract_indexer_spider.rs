//! 回放 `contracts/indexer_spider/`：搜索地址、页面解析与 `HDWinG` 促销补全逐条对拍 Python 导出的黄金结果。
//!
//! 页面解析以生产路径为准：Python 调 Rust 扩展（`backend = rust`），扩展编译不了配置时回退 `PyQuery`
//! （`backend = python`）。扩展路径逐字段严格相等；`PyQuery` 路径的值类型差异（`None` 字段、整数与浮点）
//! 按下游 `TorrentInfo` 的读法归一后比较，余下差异只允许列在 [`KNOWN_PYQUERY_DIFFS`] 里的已知项。

use std::collections::BTreeMap;

use mp_indexer::hdwing;
use mp_indexer::{Keyword, SiteSpider, SpiderError, SpiderRequest, describe_unusable_response};
use mp_meta::MediaType;
use serde_json::{Map, Value};

fn corpus(name: &str) -> Value {
    let path = format!(
        "{}/../../contracts/indexer_spider/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(&path).expect("读取契约")).expect("解析契约")
}

fn request(case: &Value) -> SpiderRequest {
    let request = &case["request"];
    let keyword = match &request["keyword"] {
        Value::String(text) => Some(Keyword::Single(text.clone())),
        Value::Array(items) => Some(Keyword::Batch(
            items
                .iter()
                .map(|item| item.as_str().unwrap().to_string())
                .collect(),
        )),
        _ => None,
    };
    let mtype = match request["mtype"].as_str() {
        Some("movie") => Some(MediaType::Movie),
        Some("tv") => Some(MediaType::Tv),
        Some("unknown") => Some(MediaType::Unknown),
        _ => None,
    };
    SpiderRequest {
        keyword,
        mtype,
        cat: request["cat"].as_str().map(str::to_string),
        page: request["page"].as_i64().unwrap_or(0),
    }
}

#[test]
fn search_urls_match_python() {
    let corpus = corpus("search.json");
    let cases = corpus["cases"].as_array().unwrap();
    assert!(cases.len() >= 50);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let expected = &case["expected"];
        let mut spider = SiteSpider::new(&case["indexer"], request(case)).expect(name);
        assert_eq!(
            Value::Bool(spider.can_search()),
            expected["can_search"],
            "{name} can_search"
        );
        match spider.search_url() {
            Ok(url) => {
                assert!(
                    expected["error"].is_null(),
                    "{name}：Python 报错 {}",
                    expected["error"]
                );
                assert_eq!(url, expected["url"].as_str().unwrap(), "{name} url");
                assert_eq!(
                    spider.result_offset() as u64,
                    expected["result_offset"].as_u64().unwrap(),
                    "{name} offset"
                );
                assert_eq!(
                    spider.result_num() as u64,
                    expected["result_num"].as_u64().unwrap(),
                    "{name} result_num"
                );
                assert_eq!(
                    spider.requested_result_media_type().map(MediaType::as_str),
                    expected["requested_result_media_type"].as_str(),
                    "{name} requested type"
                );
            }
            Err(error) => {
                let kind = match error {
                    SpiderError::Format(mp_indexer::pyurl::FormatError::MissingKey(_)) => {
                        "KeyError"
                    }
                    SpiderError::Format(mp_indexer::pyurl::FormatError::Positional) => "IndexError",
                    _ => "ValueError",
                };
                assert_eq!(Some(kind), expected["error"].as_str(), "{name} error");
            }
        }
    }
}

/// `PyQuery` 路径与本实现之间允许的已知差异：（用例，行号，字段）。
///
/// 生产环境里这些配置由 Python 解析；Rust 版统一用扩展的取值规则（文本按扩展折叠空白、日期只认标准时间等），
/// 差异只出现在用了 jQuery 伪类的配置上，逐项登记在此并在 contracts/README.md 说明。
const KNOWN_PYQUERY_DIFFS: &[(&str, usize, &str)] = &[];

/// 按下游读法归一：去掉 `None` 字段，数字一律按浮点比较。
fn normalize(row: &Map<String, Value>) -> BTreeMap<String, Value> {
    row.iter()
        .filter(|(_, value)| !value.is_null())
        .map(|(key, value)| {
            let value = match value {
                Value::Number(number) => Value::from(number.as_f64().unwrap()),
                other => other.clone(),
            };
            (key.clone(), value)
        })
        .collect()
}

#[test]
fn parse_results_match_production() {
    let corpus = corpus("parse.json");
    let pages = corpus["pages"].as_object().unwrap();
    let mut unexpected = Vec::new();
    let mut python_cases = 0;
    for case in corpus["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let html = case["html"]
            .as_str()
            .or_else(|| pages[case["html_ref"].as_str().unwrap()].as_str())
            .unwrap();
        let expected = &case["expected"];
        let mut spider = SiteSpider::new(&case["indexer"], request(case)).expect(name);
        if !case["indexer"]["search"].is_null() {
            let _ = spider.search_url();
        }
        let outcome = spider.parse(html);
        assert_eq!(
            Value::Bool(outcome.is_error),
            expected["is_error"],
            "{name} is_error"
        );
        assert_eq!(
            outcome.error_detail.as_deref(),
            expected["error_detail"].as_str(),
            "{name} error_detail"
        );
        let rows = expected["torrents"].as_array().unwrap();
        if !outcome.is_error && !rows.is_empty() {
            let native = expected["backend"] == "rust";
            assert_eq!(spider.native_parsing(), Some(native), "{name} backend");
        }
        assert_eq!(outcome.torrents.len(), rows.len(), "{name} 行数");
        let strict = expected["backend"] == "rust" || rows.is_empty();
        if !strict {
            python_cases += 1;
        }
        for (index, (actual, wanted)) in outcome.torrents.iter().zip(rows).enumerate() {
            let wanted = wanted.as_object().unwrap();
            if strict {
                assert_eq!(normalize(actual), normalize(wanted), "{name} 第 {index} 行");
                assert_eq!(
                    actual.keys().collect::<Vec<_>>().len(),
                    wanted.keys().collect::<Vec<_>>().len(),
                    "{name} 第 {index} 行字段数"
                );
                continue;
            }
            let actual = normalize(actual);
            let wanted = normalize(wanted);
            let keys: std::collections::BTreeSet<&String> =
                actual.keys().chain(wanted.keys()).collect();
            for key in keys {
                if actual.get(key) != wanted.get(key)
                    && !KNOWN_PYQUERY_DIFFS.contains(&(name, index, key.as_str()))
                {
                    unexpected.push(format!(
                        "{name}[{index}].{key}: rust={:?} python={:?}",
                        actual.get(key),
                        wanted.get(key)
                    ));
                }
            }
        }
    }
    assert!(python_cases > 0, "契约应含 PyQuery 回退用例");
    assert!(
        unexpected.is_empty(),
        "未登记的差异：\n{}",
        unexpected.join("\n")
    );
}

#[test]
fn hdwing_and_failure_descriptions_match_python() {
    let corpus = corpus("hdwing.json");
    for case in corpus["csrf_cases"].as_array().unwrap() {
        assert_eq!(
            hdwing::extract_csrf(case["html"].as_str().unwrap()).as_deref(),
            case["expected"].as_str()
        );
    }
    for case in corpus["turnstile_cases"].as_array().unwrap() {
        assert_eq!(
            Value::Bool(hdwing::is_turnstile_gated(case["html"].as_str().unwrap())),
            case["expected"]
        );
    }
    for case in corpus["placeholder_cases"].as_array().unwrap() {
        assert_eq!(
            Value::from(hdwing::placeholder_ids(case["html"].as_str().unwrap())),
            case["expected"]
        );
    }
    for case in corpus["fragment_cases"].as_array().unwrap() {
        assert_eq!(
            hdwing::format_promotion_fragment(
                case["sp_state"].as_str().unwrap(),
                case["timeout"].as_str().unwrap()
            ),
            case["expected"].as_str().unwrap(),
            "{case}"
        );
    }
    for case in corpus["promotion_map_cases"].as_array().unwrap() {
        let actual = hdwing::parse_promotion_response(&case["payload"]);
        assert_eq!(
            serde_json::to_value(actual).unwrap(),
            case["expected"],
            "{case}"
        );
    }
    for case in corpus["inject_cases"].as_array().unwrap() {
        let promotion: BTreeMap<String, String> =
            serde_json::from_value(case["promotion"].clone()).unwrap();
        assert_eq!(
            hdwing::inject_promotions(case["html"].as_str().unwrap(), &promotion),
            case["expected"].as_str().unwrap()
        );
    }
    for case in corpus["unusable_response_cases"].as_array().unwrap() {
        let status = case["status_code"]
            .as_u64()
            .map(|code| u16::try_from(code).unwrap());
        assert_eq!(
            describe_unusable_response(status, case["text"].as_str().unwrap()),
            case["expected"].as_str().unwrap()
        );
    }
}
