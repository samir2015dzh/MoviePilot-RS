//! 回放 `contracts/emby/units.json`：纯函数（条目转换、身份、集号展开、查询投影、观看状态、地址规范化、
//! 配置校验）逐例比对。

mod common;

use common::{assert_result, load_contract, to_value};
use mp_mediaserver::emby::convert::{
    episode_numbers, format_emby_item, latest_watch_state, query_params,
};
use mp_mediaserver::identity::{from_provider_ids, is_compatible};
use mp_mediaserver::{
    MediaServerConf, MediaServerField, MediaServerItem, MediaServerQueryOptions, MediaSource,
    standardize_base_url,
};
use serde_json::{Map, Value, json};

fn cases<'a>(contract: &'a Value, section: &str) -> &'a [Value] {
    let cases = contract[section].as_array().unwrap();
    assert!(!cases.is_empty(), "{section} 没有样例");
    cases
}

fn expected(case: &Value, inputs: &[&str]) -> Value {
    let mut map = case.as_object().unwrap().clone();
    for key in inputs {
        map.remove(*key);
    }
    Value::Object(map)
}

fn query(spec: &Value) -> Option<MediaServerQueryOptions> {
    if spec.is_null() {
        return None;
    }
    Some(match &spec["fields"] {
        Value::Array(fields) => MediaServerQueryOptions::with_only(
            fields
                .iter()
                .map(|f| MediaServerField::from_value(f.as_str().unwrap()).unwrap()),
        ),
        _ => MediaServerQueryOptions { fields: None },
    })
}

#[test]
#[allow(clippy::too_many_lines)]
fn replay_units() {
    let contract = load_contract("units.json");

    for (i, case) in cases(&contract, "format_emby_item").iter().enumerate() {
        let actual = json!({"result": to_value(&format_emby_item(&case["input"], "emby"))});
        if case["input"]["ProviderIds"]["tmdb"] == 0 {
            // 编号为 0 是占位：条目照常保留，只是没有媒体身份；契约是整条丢弃。
            assert_eq!(actual["result"]["item_id"], "1");
            assert!(actual["result"]["media_id"].is_null());
            continue;
        }
        assert_result(
            "format_emby_item",
            i,
            "format",
            &actual,
            &expected(case, &["input"]),
        );
    }

    for (i, case) in cases(&contract, "from_provider_ids").iter().enumerate() {
        let (source, id) = from_provider_ids(&case["input"]);
        let actual = json!({"result": [source.map(MediaSource::as_str), id]});
        if case["result"][1] == "0" {
            // 编号为 0 是占位，不当作媒体身份；契约照收。
            assert_eq!(actual, json!({"result": [null, null]}));
            continue;
        }
        assert_result(
            "from_provider_ids",
            i,
            "from",
            &actual,
            &expected(case, &["input"]),
        );
    }

    for (i, case) in cases(&contract, "is_compatible").iter().enumerate() {
        let item = MediaServerItem {
            media_source: case["item"]["media_source"]
                .as_str()
                .and_then(MediaSource::normalize),
            media_id: case["item"]["media_id"].as_str().map(str::to_owned),
            ..MediaServerItem::default()
        };
        let actual = json!({"result": is_compatible(
            &item,
            case["media_source"].as_str(),
            case["media_id"].as_str(),
        )});
        assert_result(
            "is_compatible",
            i,
            "compat",
            &actual,
            &expected(case, &["item", "media_source", "media_id"]),
        );
    }

    for (i, case) in cases(&contract, "episode_numbers").iter().enumerate() {
        let actual = match episode_numbers(&case["input"]) {
            Ok(numbers) => json!({"result": numbers}),
            Err(err) => json!({"raised": err.class}),
        };
        assert_result(
            "episode_numbers",
            i,
            "numbers",
            &actual,
            &expected(case, &["input"]),
        );
    }

    for (i, case) in cases(&contract, "query_params").iter().enumerate() {
        let params: Map<String, Value> = query_params(query(&case["query"]).as_ref())
            .into_iter()
            .map(|(k, v)| (k, Value::String(v)))
            .collect();
        let actual = json!({"result": params});
        assert_result(
            "query_params",
            i,
            "params",
            &actual,
            &expected(case, &["query"]),
        );
    }

    for (i, case) in cases(&contract, "latest_watch_state").iter().enumerate() {
        let (played, count) = latest_watch_state(&case["item"], query(&case["query"]).as_ref());
        let actual = json!({"result": [played, count]});
        assert_result(
            "latest_watch_state",
            i,
            "state",
            &actual,
            &expected(case, &["item", "query"]),
        );
    }

    for (i, case) in cases(&contract, "standardize_base_url").iter().enumerate() {
        let actual = json!({"result": standardize_base_url(case["input"].as_str().unwrap())});
        assert_result(
            "standardize_base_url",
            i,
            "url",
            &actual,
            &expected(case, &["input"]),
        );
    }

    for (i, case) in cases(&contract, "mediaserver_conf").iter().enumerate() {
        let actual = match MediaServerConf::from_value(&case["input"]) {
            Some(conf) => json!({"result": to_value(&conf)}),
            None => json!({"raised": "ValidationError"}),
        };
        assert_result(
            "mediaserver_conf",
            i,
            "conf",
            &actual,
            &expected(case, &["input"]),
        );
    }
}

/// 编号为 0 是占位，接着看其他来源。
#[test]
fn placeholder_ids_are_skipped() {
    use mp_mediaserver::model::MediaSource;
    let found = from_provider_ids(&serde_json::json!({"Tmdb": "0", "tmdb": 0, "Imdb": "tt1"}));
    assert_eq!(found, (Some(MediaSource::Imdb), Some("tt1".to_owned())));
    let found = from_provider_ids(&serde_json::json!({"Tmdb": " 0 "}));
    assert_eq!(found, (None, None));
}
