//! 对照 `contracts/scraping/nfo.json` 回放 NFO 生成：TMDB 电影/电视剧/季/集文档、TMDB 刮削器分派（季、集、
//! 剧集组查询与客户端语言）、豆瓣 NFO 与 `MediaScraperHelper` 通用 NFO。比较完整的 `toprettyxml` 文本或异常。

mod common;

use std::sync::Arc;

use common::{Recorder, contract, media, raises, settings};
use mp_scrape::PyError;
use mp_scrape::nfo::{self, TmdbNfo};
use mp_scrape::sources::TmdbScraper;
use serde_json::{Value, json};

fn outcome(result: Result<Option<String>, PyError>) -> Value {
    match result {
        Ok(nfo) => json!({"nfo": nfo}),
        Err(err) => raises(&err),
    }
}

fn expected(case: &Value) -> Value {
    case.get("raises").map_or_else(
        || json!({"nfo": case["nfo"]}),
        |class| json!({"raises": class, "message": case["message"]}),
    )
}

#[test]
fn tmdb_documents() {
    let contract = contract("nfo");
    let domain = contract["constants"]["tmdb_image_domain"].as_str().unwrap();
    let generator = TmdbNfo::new(domain);
    let cases = contract["tmdb"].as_array().unwrap();
    assert_eq!(
        cases.len() as u64,
        contract["meta"]["counts"]["tmdb"].as_u64().unwrap()
    );
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let result = match case["kind"].as_str().unwrap() {
            "tmdb_movie" => generator.movie(&media(&case["media"])),
            "tmdb_tv" => generator.tv(&media(&case["media"])),
            "tmdb_season" => TmdbNfo::season(
                case["seasoninfo"].as_object().unwrap(),
                case["season"].as_i64().unwrap(),
            ),
            "tmdb_episode" => generator.episode(
                case["episodeinfo"].as_object().unwrap(),
                case["season"].as_i64().unwrap(),
                case["episode"].as_i64().unwrap(),
            ),
            other => panic!("未知类型 {other}"),
        };
        assert_eq!(outcome(result.map(Some)), expected(case), "{name}");
    }
}

#[tokio::test]
async fn tmdb_dispatch() {
    let contract = contract("nfo");
    let settings = settings(&[]);
    for case in contract["dispatch"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let recorder = Arc::new(Recorder::new(case));
        let scraper = TmdbScraper::new(recorder.clone());
        let result = scraper
            .metadata_nfo(
                &settings,
                case.get("begin_episode").and_then(Value::as_i64),
                &media(&case["media"]),
                case["season"].as_i64(),
                case["episode"].as_i64(),
            )
            .await;
        assert_eq!(outcome(result), expected(case), "{name}");
        assert_eq!(recorder.calls(), case["calls"], "{name}");
    }
}

#[test]
fn douban_and_helper() {
    let contract = contract("nfo");
    for case in contract["douban"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let result = nfo::douban_nfo(&media(&case["media"]), case["season"].as_i64());
        assert_eq!(outcome(result.map(Some)), expected(case), "{name}");
    }
    for case in contract["helper"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let result = nfo::helper_nfo(
            &media(&case["media"]),
            case["season"].as_i64(),
            case["episode"].as_i64(),
        );
        assert_eq!(outcome(result.map(Some)), expected(case), "{name}");
    }
}
