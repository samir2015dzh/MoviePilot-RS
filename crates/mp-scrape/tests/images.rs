//! 对照 `contracts/scraping/images.json` 回放图片清单与补图：TMDB 刮削器的 `get_metadata_img`（主图回填、季海报、
//! 单集截图、原语言图片与查询语言）、季海报命名、TMDB 图片择优、`_process_tmdb_images`、TMDB/豆瓣模块的
//! `obtain_images`、豆瓣与 `MediaScraperHelper` 的图片清单。

mod common;

use std::sync::Arc;

use common::{Recorder, contract, image_fields, media, overrides, pairs, raises, settings};
use mp_scrape::nfo;
use mp_scrape::sources::{self, TmdbScraper};
use serde_json::{Value, json};

#[tokio::test]
async fn tmdb_images() {
    let contract = contract("images");
    let cases = contract["tmdb"].as_array().unwrap();
    assert_eq!(
        cases.len() as u64,
        contract["meta"]["counts"]["tmdb"].as_u64().unwrap()
    );
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let settings = settings(&overrides(case));
        let recorder = Arc::new(Recorder::new(case));
        let scraper = TmdbScraper::new(recorder.clone());
        let mut info = media(&case["media"]);
        let result = scraper
            .metadata_img(
                &settings,
                &mut info,
                case["season"].as_i64(),
                case["episode"].as_i64(),
            )
            .await;
        match result {
            Ok(images) => assert_eq!(pairs(&images), case["images"], "{name}"),
            Err(err) => {
                assert_eq!(raises(&err)["raises"], case["raises"], "{name}");
                assert_eq!(raises(&err)["message"], case["message"], "{name}");
            }
        }
        assert_eq!(recorder.calls(), case["calls"], "{name}");
        assert_eq!(image_fields(&info), case["media_after"], "{name}");
    }
}

#[test]
fn season_posters_and_pick() {
    let contract = contract("images");
    let settings = settings(&[]);
    for case in contract["season_poster"].as_array().unwrap() {
        let result = TmdbScraper::season_poster(
            &settings,
            case["info"].as_object().unwrap(),
            case["season"].as_i64().unwrap(),
        )
        .expect("季海报");
        let (name, url) = result.unwrap_or_default();
        assert_eq!(
            json!([name, url]),
            json!([case["name"], case["url"]]),
            "{case}"
        );
    }
    for case in contract["pick"].as_array().unwrap() {
        let result =
            sources::pick_best_tmdb_image_item(Some(&case["images"]), case["locale"].as_str());
        assert_eq!(result.unwrap_or(&Value::Null), &case["result"], "{case}");
    }
}

#[test]
fn process_tmdb_images() {
    let contract = contract("images");
    for case in contract["process"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let locale = case["locale"].clone();
        let settings = settings(&[("TMDB_LOCALE", &locale)]);
        let mut info = media(&case["media"]);
        sources::process_tmdb_images(&settings, &mut info, &case["images"]).expect(name);
        assert_eq!(image_fields(&info), case["media_after"], "{name}");
    }
}

#[tokio::test]
async fn obtain_images() {
    let contract = contract("images");
    for case in contract["obtain"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let settings = settings(&overrides(case));
        let recorder = Recorder::new(case);
        let mut info = media(&case["media"]);
        let result = if case["module"] == "tmdb" {
            sources::tmdb_obtain_images(&recorder, &settings, &mut info).await
        } else {
            sources::douban_obtain_images(&recorder, &settings, &mut info).await
        };
        // Python 模块原样返回传入的媒体信息（就地回填）。
        assert!(case["returned_same"].as_bool().unwrap(), "{name}");
        result.expect(name);
        assert_eq!(recorder.calls(), case["calls"], "{name}");
        assert_eq!(image_fields(&info), case["media_after"], "{name}");
    }
}

#[test]
fn douban_and_helper_images() {
    let contract = contract("images");
    for case in contract["douban"].as_array().unwrap() {
        let images = nfo::douban_images(
            &media(&case["media"]),
            case["season"].as_i64(),
            case["episode"].as_i64(),
        );
        assert_eq!(
            pairs(images.iter().map(|(a, b)| (a, b))),
            case["images"],
            "{case}"
        );
    }
    for case in contract["helper"].as_array().unwrap() {
        let images = nfo::helper_images(
            &media(&case["media"]),
            case["season"].as_i64(),
            case["episode"].as_i64(),
        );
        assert_eq!(
            pairs(images.iter().map(|(a, b)| (a, b))),
            case["images"],
            "{case}"
        );
    }
}
