//! 图片偏好怎样决定用哪张图：首选来源、按分辨率与文字筛选候选（官方 v3.4.2 的 1eab25af3）。

mod common;

use std::sync::Arc;

use mp_media::artwork::CandidateFilter;
use mp_meta::MediaType;
use mp_recognize::MediaInfo;
use mp_scrape::sources::{FanartSource, ImageMap, TmdbSource};
use mp_scrape::storage::BoxFuture;
use mp_scrape::{ArtworkPreferences, MetadataModules, ScrapeSettings, TmdbScraper};
use serde_json::{Map, Value, json};

/// TMDB 只有一部电影的详情，其余接口都查不到。
struct Tmdb(Value);

impl TmdbSource for Tmdb {
    fn tv_season_detail<'a>(
        &'a self,
        _language: Option<&'a str>,
        _tmdbid: &'a Value,
        _season: i64,
    ) -> BoxFuture<'a, Map<String, Value>> {
        Box::pin(async { Map::new() })
    }

    fn tv_group_detail<'a>(
        &'a self,
        _language: Option<&'a str>,
        _group_id: &'a str,
        _season: i64,
    ) -> BoxFuture<'a, Map<String, Value>> {
        Box::pin(async { Map::new() })
    }

    fn images<'a>(
        &'a self,
        _language: Option<&'a str>,
        _movie: bool,
        _tmdbid: &'a Value,
        _original_language: Option<&'a str>,
    ) -> BoxFuture<'a, Map<String, Value>> {
        Box::pin(async { Map::new() })
    }

    fn info<'a>(
        &'a self,
        _language: Option<&'a str>,
        _mtype: Option<MediaType>,
        _tmdbid: &'a Value,
    ) -> BoxFuture<'a, Option<Map<String, Value>>> {
        Box::pin(async { self.0.as_object().cloned() })
    }
}

struct Fanart;

impl FanartSource for Fanart {
    fn metadata_img<'a>(
        &'a self,
        _media: &'a MediaInfo,
        _season: Option<i64>,
        _episode: Option<i64>,
        _filter: CandidateFilter,
    ) -> BoxFuture<'a, Option<ImageMap>> {
        let images = ["poster", "backdrop", "logo"]
            .map(|kind| (format!("{kind}.png"), format!("https://fanart/{kind}.png")));
        Box::pin(async move { Some(images.into_iter().collect()) })
    }

    fn obtain_images<'a>(&'a self, _media: &'a mut MediaInfo) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }
}

/// 媒体上的海报已经被展示环节换成 Fanart 的图。
async fn images(artwork: Value, detail: Value) -> Vec<(String, String)> {
    let modules = MetadataModules {
        fanart: Some(Arc::new(Fanart)),
        tmdb: Some(TmdbScraper::new(Arc::new(Tmdb(movie_detail())))),
        douban: None,
        douban_enabled: true,
    };
    let settings = ScrapeSettings {
        artwork: ArtworkPreferences::parse(&artwork).unwrap(),
        ..common::settings(&[])
    };
    let media = json!({
        "type": "电影",
        "title": "搏击俱乐部",
        "media_source": "themoviedb",
        "media_id": "550",
        "tmdb_id": 550,
        "original_language": "en",
        "poster_path": "https://fanart/poster.png",
        "backdrop_path": "https://fanart/backdrop.png",
        "tmdb_info": detail,
    });
    let mut media = MediaInfo::from_dict(media.as_object().unwrap()).unwrap();
    let before = media.clone();
    let found = modules
        .metadata_img(&settings, &mut media, None, None)
        .await;
    // 媒体信息还要用于入库和通知，刮削时换图不能改到它。
    assert_eq!(media.get("poster_path"), before.get("poster_path"));
    let mut found: Vec<_> = found.unwrap().into_iter().collect();
    found.sort();
    found
}

fn movie_detail() -> Value {
    let image = |path: &str, width: i64, height: i64, language: Value, vote: f64| {
        json!({
            "file_path": path,
            "width": width,
            "height": height,
            "iso_639_1": language,
            "vote_average": vote,
            "vote_count": 10,
        })
    };
    json!({
        "id": 550,
        "media_type": "movie",
        "poster_path": "/poster.jpg",
        "backdrop_path": "/backdrop.jpg",
        "images": {
            "posters": [
                image("/poster.jpg", 1000, 1500, json!("zh"), 9.0),
                image("/poster-large.png", 2000, 3000, json!("en"), 5.0),
            ],
            "backdrops": [
                image("/backdrop.jpg", 1280, 720, Value::Null, 9.0),
                image("/backdrop-4k.jpg", 3840, 2160, json!("en"), 5.0),
                image("/backdrop-4k-plain.jpg", 3840, 2160, Value::Null, 4.0),
            ],
        },
    })
}

fn url_of<'a>(images: &'a [(String, String)], kind: &str) -> &'a str {
    let mut found = images.iter().filter(|(name, _)| name.starts_with(kind));
    let url = &found.next().unwrap().1;
    assert!(found.next().is_none(), "同一类只留一张：{images:?}");
    url
}

#[tokio::test]
async fn the_preferred_source_replaces_only_its_kind() {
    // 详情缺失，或同号的其实是电视剧时，重新查一次详情。
    let wrong = json!({"id": 550, "media_type": "tv", "poster_path": "/tv.jpg"});
    for detail in [movie_detail(), json!({}), wrong] {
        let found = images(json!({"sources": {"movie_poster": "themoviedb"}}), detail).await;
        assert!(url_of(&found, "poster").ends_with("/poster.jpg"));
        assert_eq!(url_of(&found, "logo"), "https://fanart/logo.png");
    }
}

#[tokio::test]
async fn candidates_are_filtered_by_preference() {
    let artwork = |preferences: Value| {
        json!({
            "sources": {"movie_poster": "themoviedb", "movie_backdrop": "themoviedb"},
            "preferences": preferences,
        })
    };
    let found = images(
        artwork(json!({"poster_resolution": "high", "backdrop_resolution": "4k"})),
        movie_detail(),
    )
    .await;
    assert!(url_of(&found, "poster").ends_with("/poster-large.png"));
    assert!(url_of(&found, "backdrop").contains("/backdrop-4k"));
    let found = images(
        artwork(json!({"backdrop_resolution": "4k", "textless_backdrop": true})),
        movie_detail(),
    )
    .await;
    assert!(url_of(&found, "backdrop").ends_with("/backdrop-4k-plain.jpg"));
    // 没有符合的就保留原来的那张。
    let found = images(
        artwork(json!({"backdrop_resolution": "1080p"})),
        movie_detail(),
    )
    .await;
    assert!(url_of(&found, "backdrop").ends_with("/backdrop.jpg"));
}
