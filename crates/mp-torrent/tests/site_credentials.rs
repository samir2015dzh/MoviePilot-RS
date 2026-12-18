//! 同来源站点凭据补齐：只读 `site` 表（Python `_with_site_credentials`）。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::sync::Arc;

use mp_torrent::identity::ResourceRef;
use mp_torrent::resource::{
    PgSiteCredentials, SiteCredential, SiteCredentialSource, UserAgentConfig,
};
use mp_torrent::{
    HttpTorrentTransport, InvalidTorrentCache, ResourceFetcher, TorrentFileCache, TorrentHelper,
    TorrentSource,
};
use sqlx::PgPool;
use support::TestDb;

async fn seed(pool: &PgPool) {
    for (id, url, cookie, ua) in [
        (1, "https://pt.example/", Some("uid=1"), Some("site-ua")),
        (2, "https://other.example/", Some("uid=2"), None),
        (3, "https://nocookie.example/", None, Some("ua3")),
        (4, "https://twin.example/", Some("uid=4"), None),
        (5, "https://twin.example:443/", Some("uid=5"), None),
    ] {
        sqlx::query("INSERT INTO site (id, name, url, cookie, ua) VALUES ($1, $2, $3, $4, $5)")
            .bind(id)
            .bind(format!("site{id}"))
            .bind(url)
            .bind(cookie)
            .bind(ua)
            .execute(pool)
            .await
            .unwrap();
    }
}

fn fetcher(pool: &PgPool) -> ResourceFetcher {
    let dir = std::env::temp_dir().join(format!("mp-torrent-site-{}", std::process::id()));
    let helper = TorrentHelper::new(
        Arc::new(HttpTorrentTransport),
        TorrentFileCache::new(dir),
        InvalidTorrentCache::default(),
    );
    ResourceFetcher::new(
        helper,
        Arc::new(PgSiteCredentials::new(pool.clone())),
        UserAgentConfig::default(),
    )
}

fn source(site: Option<i64>, enclosure: &str) -> TorrentSource {
    TorrentSource {
        resource: ResourceRef {
            site,
            enclosure: Some(enclosure.to_owned()),
            ..ResourceRef::default()
        },
        title: "t".to_owned(),
        ..TorrentSource::default()
    }
}

#[tokio::test]
async fn site_credentials_from_site_table() {
    let db = TestDb::create("torrentsite").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    seed(&pool).await;

    let sites = PgSiteCredentials::new(pool.clone());
    assert_eq!(
        sites.get(1).await.unwrap(),
        Some(SiteCredential {
            id: 1,
            url: "https://pt.example/".to_owned(),
            cookie: Some("uid=1".to_owned()),
            ua: Some("site-ua".to_owned()),
        })
    );
    assert_eq!(sites.get(99).await.unwrap(), None);
    assert_eq!(sites.get(i64::MAX).await.unwrap(), None);
    let ids: Vec<i64> = sites.list().await.unwrap().iter().map(|s| s.id).collect();
    assert_eq!(ids, [1, 2, 3, 4, 5]);

    let fetcher = fetcher(&pool);

    // 按站点 ID 补齐 Cookie 与缺失的 UA。
    let got = fetcher
        .with_site_credentials(&source(Some(1), "https://pt.example/dl?id=1"))
        .await;
    assert_eq!(got.site_cookie.as_deref(), Some("uid=1"));
    assert_eq!(got.site_ua.as_deref(), Some("site-ua"));

    // 已有 UA 不覆盖。
    let mut with_ua = source(Some(1), "https://pt.example/dl?id=1");
    with_ua.site_ua = Some("mine".to_owned());
    let got = fetcher.with_site_credentials(&with_ua).await;
    assert_eq!(got.site_cookie.as_deref(), Some("uid=1"));
    assert_eq!(got.site_ua.as_deref(), Some("mine"));

    // 已有 Cookie 原样返回。
    let mut with_cookie = source(Some(1), "https://pt.example/dl?id=1");
    with_cookie.site_cookie = Some("keep".to_owned());
    assert_eq!(
        fetcher.with_site_credentials(&with_cookie).await,
        with_cookie
    );

    // 来源不同的下载地址不补齐（防止把 Cookie 发往外站）。
    let foreign = source(Some(1), "https://cdn.example/a.torrent");
    assert_eq!(fetcher.with_site_credentials(&foreign).await, foreign);

    // 站点没有 Cookie 不补齐。
    let bare = source(Some(3), "https://nocookie.example/a");
    assert_eq!(fetcher.with_site_credentials(&bare).await, bare);

    // 没有站点 ID 时按来源唯一匹配。
    let got = fetcher
        .with_site_credentials(&source(None, "https://other.example/x"))
        .await;
    assert_eq!(got.site_cookie.as_deref(), Some("uid=2"));
    assert_eq!(got.site_ua, None);

    // 同来源的站点不止一个时不补齐。
    let twin = source(None, "https://twin.example/x");
    assert_eq!(fetcher.with_site_credentials(&twin).await, twin);

    pool.close().await;
}
