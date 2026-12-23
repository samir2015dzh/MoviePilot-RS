//! 接到真实识别链：按媒体身份取二级分类。TMDB 由本机模拟，分类由替身写入。

#[path = "../../mp-recognize/tests/support/chain.rs"]
mod chain;
#[path = "../../mp-recognize/tests/support/mod.rs"]
mod support;

use std::sync::Arc;

use chain::ChainEnv;
use mp_meta::{MediaType, ParseOptions};
use mp_plugin_subscribegroup::host::{Categories, ChainCategories};
use mp_recognize::ChainHandle;
use mp_recognize::hooks::MediaFinalizer;
use mp_recognize::media_info::MediaInfo;
use mp_runtime::event::BoxFuture;
use serde_json::{Map, Value, json};
use support::MockProxy;

/// 只给 77 号写分类。
#[derive(Debug)]
struct Classifier;

impl MediaFinalizer for Classifier {
    fn finalize(&self, mut media: MediaInfo) -> BoxFuture<'_, MediaInfo> {
        Box::pin(async {
            if media.get("tmdb_id") == Some(&json!(77)) {
                media.set("category", json!("日番"));
            }
            media
        })
    }
}

fn show(id: i64) -> Value {
    json!({"path": format!("/3/tv/{id}"), "responses": [{"json": {
        "id": id, "name": "长夜列车", "original_name": "Night Train", "original_language": "ja", "first_air_date": "2021-03-01",
        "genre_ids": [16], "genres": [{"id": 16, "name": "动画"}], "seasons": [], "popularity": 1.0, "vote_average": 8.0,
    }}]})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn categories_come_from_the_chain() {
    let dir = std::env::temp_dir().join(format!("mp100-recognize-{}", std::process::id()));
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
    let chain = parts.chain.with_finalizer(Arc::new(Classifier));
    let categories = ChainCategories(ChainHandle::from(chain));
    let find = |id| categories.category(MediaType::Tv, "themoviedb", id);

    proxy.configure(&[show(77), show(78)], None);
    assert_eq!(find("77").await, Ok(Some("日番".to_owned())));
    assert_eq!(find("78").await, Ok(None), "识别到了但没有分类");
    assert!(find("79").await.is_err(), "识别不到");
    let _ = std::fs::remove_dir_all(&dir);
}
