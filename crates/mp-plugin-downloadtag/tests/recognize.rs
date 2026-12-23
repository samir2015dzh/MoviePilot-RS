//! 接到真实识别链：分清“确认查无此片”与“暂时查不到”，前者才能永久缓存。TMDB 由本机模拟。

#[path = "../../mp-recognize/tests/support/chain.rs"]
mod chain;
#[path = "../../mp-recognize/tests/support/mod.rs"]
mod support;

use std::sync::Arc;

use chain::ChainEnv;
use mp_meta::{ParseOptions, parse_metainfo};
use mp_plugin_downloadtag::host::{ChainMedia, Media, Titles};
use mp_recognize::ChainHandle;
use serde_json::{Map, Value, json};
use support::MockProxy;

const NAME: &str = "Night.Train.S01.2021.1080p.WEB-DL";

fn show() -> Value {
    json!({
        "id": 77, "name": "长夜列车", "original_name": "Night Train", "original_language": "en", "first_air_date": "2021-03-01",
        "genre_ids": [16, 18], "genres": [{"id": 16, "name": "动画"}, {"id": 18, "name": "剧情"}], "seasons": [],
        "popularity": 1.0, "vote_average": 8.0,
    })
}

fn found() -> Vec<Value> {
    let search = json!({"page": 1, "results": [show()], "total_pages": 1, "total_results": 1});
    let route = |path: &str, body: Value| json!({"path": path, "responses": [{"json": body}]});
    vec![route("/3/search/tv", search), route("/3/tv/77", show())]
}

fn nothing() -> Vec<Value> {
    let empty = json!({"page": 1, "results": [], "total_pages": 0, "total_results": 0});
    ["tv", "movie", "multi"]
        .map(|kind| json!({"path": format!("/3/search/{kind}"), "responses": [{"json": empty}]}))
        .into()
}

struct Fixture {
    proxy: MockProxy,
    media: ChainMedia,
    dir: std::path::PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn fixture(label: &str) -> Fixture {
    let dir = std::env::temp_dir().join(format!("mp99-{label}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("临时目录");
    let proxy = MockProxy::start(Map::new()).await;
    let env = ChainEnv {
        proxy: &proxy,
        fake_key: "contract-key",
        fake_key2: "contract-key-2",
        load_ts: "20260101",
        call_ts: "20260101",
        user_agent: "contract",
        user_uid: "contract",
    };
    let values = json!({"MEDIA_RECOGNIZE_SHARE": false, "RECOGNIZE_SOURCE": "themoviedb"});
    let settings = chain::load_settings(
        &dir,
        values.as_object().expect("设置"),
        "contract-key",
        &proxy.url(),
    );
    let parts = env.build(&settings, &Arc::new(ParseOptions::default()));
    let media = ChainMedia(ChainHandle::from(parts.chain));
    Fixture { proxy, media, dir }
}

async fn recognize(media: &ChainMedia) -> Result<Option<Titles>, String> {
    let mut meta = parse_metainfo(NAME, None, None, &media.parse_options());
    media.recognize(&mut meta).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_match_gives_the_title() {
    let f = fixture("match").await;
    f.proxy.configure(&found(), None);
    let titles = recognize(&f.media).await.expect("识别").expect("标题");
    assert_eq!(titles.title, "长夜列车");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_confirmed_miss_is_final() {
    let f = fixture("miss").await;
    // 连不上 TMDB：不是结论。
    f.proxy
        .configure(&found(), Some(&json!({"api.themoviedb.org": 1000})));
    assert!(recognize(&f.media).await.is_err());
    // 查得到结果、但没有这部：确认查无此片。
    f.proxy.configure(&nothing(), None);
    assert_eq!(recognize(&f.media).await, Ok(None));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn genres_tell_failure_from_missing() {
    let f = fixture("genres").await;
    f.proxy
        .configure(&found(), Some(&json!({"api.themoviedb.org": 1000})));
    assert!(f.media.tv_genres("77").await.is_err());
    f.proxy.configure(&found(), None);
    assert_eq!(f.media.tv_genres("77").await, Ok(Some(vec![16, 18])));
    assert_eq!(f.media.tv_genres("不是编号").await, Ok(None));
}
