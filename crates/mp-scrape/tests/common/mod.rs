//! 刮削契约回放共用的工具：契约读取、媒体信息构造、配置快照与 TMDB/豆瓣查询替身（同导出脚本的
//! `_FakeTmdbApi`/`_FakeDoubanApi`：记录 `{language, method, args}`，按用例应答，缺省为空对象，
//! `get_info` 缺省为 `None`）。

#![allow(dead_code)]

use std::path::Path;
use std::sync::Mutex;

use mp_meta::MediaType;
use mp_recognize::MediaInfo;
use mp_scrape::sources::{DoubanPhotos, TmdbSource};
use mp_scrape::storage::BoxFuture;
use mp_scrape::{PyError, ScrapeSettings};
use serde_json::{Map, Value, json};

/// 读取 `contracts/scraping/<name>.json`。
pub fn contract(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/scraping")
        .join(format!("{name}.json"));
    serde_json::from_str(&std::fs::read_to_string(path).expect("读取契约")).expect("契约是 JSON")
}

/// `MediaInfo().from_dict(spec)`。
pub fn media(spec: &Value) -> MediaInfo {
    MediaInfo::from_dict(spec.as_object().expect("媒体是对象")).expect("媒体信息")
}

/// 异常的契约形式。
pub fn raises(err: &PyError) -> Value {
    json!({"raises": err.class, "message": err.message})
}

/// 契约形式的图片清单（`[[name, url], ...]`）。
pub fn pairs<'a>(images: impl IntoIterator<Item = (&'a String, &'a String)>) -> Value {
    Value::from(
        images
            .into_iter()
            .map(|(name, url)| json!([name, url]))
            .collect::<Vec<_>>(),
    )
}

/// 导出脚本记录的四个图片字段。
pub fn image_fields(media: &MediaInfo) -> Value {
    let mut out = Map::new();
    for key in ["poster_path", "backdrop_path", "logo_path", "logo_language"] {
        out.insert(
            key.to_owned(),
            media.get(key).cloned().unwrap_or(Value::Null),
        );
    }
    Value::Object(out)
}

/// 刮削配置快照：Python 默认值上叠加契约的覆盖项。
pub fn settings(overrides: &[(&str, &Value)]) -> ScrapeSettings {
    let mut settings = ScrapeSettings {
        scrap_source: "themoviedb".to_owned(),
        recognize_source: "themoviedb".to_owned(),
        tmdb_locale: "zh".to_owned(),
        tmdb_image_domain: "image.tmdb.org".to_owned(),
        tmdb_scrap_original_image: false,
        season_image_to_root: true,
        image_alias: true,
        scrap_4k_background: true,
        video_extensions: Vec::new(),
        season_zero_names: Vec::new(),
        artwork: mp_scrape::ArtworkPreferences::default(),
    };
    for (key, value) in overrides {
        match *key {
            "TMDB_LOCALE" => value
                .as_str()
                .unwrap()
                .clone_into(&mut settings.tmdb_locale),
            "RECOGNIZE_SOURCE" => value
                .as_str()
                .unwrap()
                .clone_into(&mut settings.recognize_source),
            "SCRAP_SOURCE" => value
                .as_str()
                .unwrap()
                .clone_into(&mut settings.scrap_source),
            "TMDB_SCRAP_ORIGINAL_IMAGE" => {
                settings.tmdb_scrap_original_image = value.as_bool().unwrap();
            }
            other => panic!("未支持的配置覆盖 {other}"),
        }
    }
    settings
}

/// 用例中 `settings` 对象的覆盖项。
pub fn overrides(case: &Value) -> Vec<(&str, &Value)> {
    case.get("settings")
        .and_then(Value::as_object)
        .map(|map| map.iter().map(|(k, v)| (k.as_str(), v)).collect())
        .unwrap_or_default()
}

/// TMDB/豆瓣查询替身。
#[derive(Default)]
pub struct Recorder {
    calls: Mutex<Vec<Value>>,
    responses: Map<String, Value>,
}

impl Recorder {
    /// 以用例的 `responses` 构造。
    pub fn new(case: &Value) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            responses: case
                .get("responses")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
        }
    }

    /// 记录的调用。
    pub fn calls(&self) -> Value {
        Value::from(self.calls.lock().unwrap().clone())
    }

    fn answer(&self, language: Option<&str>, method: &str, args: &Value) -> Value {
        self.calls
            .lock()
            .unwrap()
            .push(json!({"language": language, "method": method, "args": args.clone()}));
        self.responses.get(method).cloned().unwrap_or_else(|| {
            if method == "get_info" {
                Value::Null
            } else {
                json!({})
            }
        })
    }

    fn object(&self, language: Option<&str>, method: &str, args: &Value) -> Map<String, Value> {
        match self.answer(language, method, args) {
            Value::Object(map) => map,
            other => panic!("{method} 的应答不是对象：{other}"),
        }
    }
}

impl TmdbSource for Recorder {
    fn tv_season_detail<'a>(
        &'a self,
        language: Option<&'a str>,
        tmdbid: &'a Value,
        season: i64,
    ) -> BoxFuture<'a, Map<String, Value>> {
        Box::pin(
            async move { self.object(language, "get_tv_season_detail", &json!([tmdbid, season])) },
        )
    }

    fn tv_group_detail<'a>(
        &'a self,
        language: Option<&'a str>,
        group_id: &'a str,
        season: i64,
    ) -> BoxFuture<'a, Map<String, Value>> {
        Box::pin(
            async move { self.object(language, "get_tv_group_detail", &json!([group_id, season])) },
        )
    }

    fn images<'a>(
        &'a self,
        language: Option<&'a str>,
        movie: bool,
        tmdbid: &'a Value,
        original_language: Option<&'a str>,
    ) -> BoxFuture<'a, Map<String, Value>> {
        let method = if movie {
            "get_movie_images"
        } else {
            "get_tv_images"
        };
        Box::pin(async move { self.object(language, method, &json!([tmdbid, original_language])) })
    }

    fn info<'a>(
        &'a self,
        language: Option<&'a str>,
        mtype: Option<MediaType>,
        tmdbid: &'a Value,
    ) -> BoxFuture<'a, Option<Map<String, Value>>> {
        Box::pin(async move {
            match self.answer(
                language,
                "get_info",
                &json!([mtype.map(MediaType::as_str), tmdbid]),
            ) {
                Value::Object(map) => Some(map),
                Value::Null => None,
                other => panic!("get_info 的应答不是对象：{other}"),
            }
        })
    }
}

impl DoubanPhotos for Recorder {
    fn photos<'a>(&'a self, movie: bool, douban_id: &'a str) -> BoxFuture<'a, Option<Value>> {
        let method = if movie { "movie_photos" } else { "tv_photos" };
        Box::pin(async move {
            match self.answer(None, method, &json!([douban_id])) {
                Value::Null => None,
                other => Some(other),
            }
        })
    }
}
