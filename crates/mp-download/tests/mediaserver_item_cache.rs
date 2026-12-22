//! 媒体服务器条目缓存查询（Python `MediaServerOper.exists`/`get_item_id`）。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use mp_download::existence::{ItemQuery, MediaServerItemCache};
use sqlx::PgPool;
use support::TestDb;

#[allow(clippy::too_many_arguments, reason = "一行缓存条目的各列")]
async fn insert(
    pool: &PgPool,
    server: &str,
    item_id: &str,
    item_type: &str,
    title: &str,
    year: &str,
    identity: Option<(&str, &str)>,
    seasons: &str,
) {
    sqlx::query(
        "INSERT INTO mediaserveritem \
         (server, item_id, item_type, title, year, media_source, media_id, seasoninfo) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8::json)",
    )
    .bind(server)
    .bind(item_id)
    .bind(item_type)
    .bind(title)
    .bind(year)
    .bind(identity.map(|(source, _)| source))
    .bind(identity.map(|(_, id)| id))
    .bind(seasons)
    .execute(pool)
    .await
    .unwrap();
}

fn query(title: &str, year: &str, identity: Option<(&str, &str)>) -> ItemQuery {
    ItemQuery {
        server: None,
        mtype: Some("电视剧".into()),
        title: Some(title.into()),
        year: Some(year.into()),
        media_source: identity.map(|(source, _)| source.to_owned()),
        media_id: identity.map(|(_, id)| id.to_owned()),
        season: None,
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines, reason = "同一份缓存数据上逐条核对查询规则")]
async fn item_cache_follows_python_lookup_rules() {
    let db = TestDb::create("mediaserver_item").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let tmdb = Some(("themoviedb", "1"));
    insert(
        &pool,
        "emby",
        "e1",
        "电视剧",
        "Show",
        "2020",
        tmdb,
        r#"{"1": [1, 2]}"#,
    )
    .await;
    insert(
        &pool,
        "jelly",
        "j1",
        "电视剧",
        "Show",
        "2020",
        tmdb,
        r#"{"2": [1]}"#,
    )
    .await;
    // 另一来源的同名作品（跨来源回退的候选）。
    insert(
        &pool,
        "emby",
        "e2",
        "电视剧",
        "Other",
        "2021",
        Some(("douban", "d1")),
        r#"{"1": [1]}"#,
    )
    .await;
    insert(
        &pool,
        "jelly",
        "j2",
        "电视剧",
        "Other",
        "2021",
        Some(("douban", "d1")),
        r#"{"3": [1]}"#,
    )
    .await;
    // 同名同年的两部不同作品：无法区分。
    insert(
        &pool,
        "emby",
        "e3",
        "电视剧",
        "Twin",
        "2022",
        Some(("douban", "d2")),
        "{}",
    )
    .await;
    insert(
        &pool,
        "emby",
        "e4",
        "电视剧",
        "Twin",
        "2022",
        Some(("douban", "d3")),
        "{}",
    )
    .await;
    // 没有身份的旧缓存。
    insert(&pool, "emby", "e5", "电影", "Plain", "2019", None, "{}").await;
    let cache = MediaServerItemCache::new(pool.clone());

    // 精确身份；限定服务器。
    assert_eq!(
        cache
            .get_item_id(&query("Show", "2020", tmdb))
            .await
            .unwrap()
            .as_deref(),
        Some("e1")
    );
    let mut scoped = query("Show", "2020", tmdb);
    scoped.server = Some("jelly".into());
    assert_eq!(
        cache.get_item_id(&scoped).await.unwrap().as_deref(),
        Some("j1")
    );
    // 带季号时要求条目包含该季。
    scoped.season = Some(1);
    assert_eq!(cache.get_item_id(&scoped).await.unwrap(), None);

    // 类型不同时精确身份不命中，同来源条目也不作跨来源候选。
    let mut movie = query("Show", "2020", tmdb);
    movie.mtype = Some("电影".into());
    assert_eq!(cache.get_item_id(&movie).await.unwrap(), None);

    // 跨来源回退：同一身份的多个条目取首条，有季号时优先包含该季的条目。
    let other = query("Other", "2021", Some(("themoviedb", "9")));
    assert_eq!(
        cache.get_item_id(&other).await.unwrap().as_deref(),
        Some("e2")
    );
    let mut other_season = other.clone();
    other_season.season = Some(3);
    assert_eq!(
        cache.get_item_id(&other_season).await.unwrap().as_deref(),
        Some("j2")
    );
    let mut missing_season = other.clone();
    missing_season.season = Some(5);
    assert_eq!(cache.get_item_id(&missing_season).await.unwrap(), None);
    // 跨来源需要标题和年份。
    let mut no_year = other.clone();
    no_year.year = None;
    assert_eq!(cache.get_item_id(&no_year).await.unwrap(), None);
    // 同名同年的不同作品：判为未入库。
    assert_eq!(
        cache
            .get_item_id(&query("Twin", "2022", Some(("themoviedb", "9"))))
            .await
            .unwrap(),
        None
    );

    // 没有身份时按标题、类型与年份查询。
    let mut plain = query("Plain", "2019", None);
    plain.mtype = Some("电影".into());
    assert_eq!(
        cache.get_item_id(&plain).await.unwrap().as_deref(),
        Some("e5")
    );
    plain.year = None;
    assert_eq!(
        cache.get_item_id(&plain).await.unwrap().as_deref(),
        Some("e5")
    );
    plain.mtype = Some(String::new());
    assert_eq!(
        cache.get_item_id(&plain).await.unwrap().as_deref(),
        Some("e5")
    );
    plain.year = Some("2018".into());
    assert_eq!(cache.get_item_id(&plain).await.unwrap(), None);
    // 没有身份也没有标题。
    let empty = ItemQuery::default();
    assert_eq!(cache.get_item_id(&empty).await.unwrap(), None);
}
