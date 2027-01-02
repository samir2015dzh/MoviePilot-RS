//! 契约之外的站点访问行为：专站适配器注册表、资源包不可用时的处理，以及 `HttpSite` 对真实 HTTP 服务的收发。

#[path = "../../mp-db/tests/support/mod.rs"]
mod db;
mod support;

use std::sync::{Arc, Mutex};

use mp_site::throttle::RequestRateLimiter;
use mp_site_access::flaresolverr::NOT_CONFIGURED;
use mp_site_access::http::{RedirectPolicy, open_get};
use mp_site_access::module::SearchOutcome;
use mp_site_access::{
    AccessSettings, AdapterRegistry, AdapterSearch, HttpError, HttpSite, SearchArguments,
    SearchFailure, SiteAccess, SiteAdapter, SiteBody, SiteHttp, SiteRequest, UnavailableBrowser,
};
use mp_torrent::transport::BoxFuture;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use support::{FakeHttp, FakeSites, access, settings, statistics};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

const TNODE: &str = "TNodeSpider";

/// 记录收到的搜索参数的合成适配器。
#[derive(Default)]
struct Recorder {
    calls: Mutex<Vec<SearchArguments>>,
    fail: bool,
}

impl SiteAdapter for Recorder {
    fn manages_request_throttle(&self) -> bool {
        true
    }
    fn keeps_keyword(&self, keyword: &str) -> bool {
        keyword.starts_with("https://")
    }
    fn search_page_size(&self, _keyword: Option<&str>) -> Option<i64> {
        None
    }
    fn user_agent(&self, _settings: &AccessSettings, _site_ua: Option<&str>) -> Option<String> {
        Some("Adapter/1".into())
    }
    fn search<'a>(
        &'a self,
        _access: &'a SiteAccess,
        _site: &'a Value,
        arguments: &'a SearchArguments,
    ) -> BoxFuture<'a, Result<AdapterSearch, SearchFailure>> {
        self.calls.lock().unwrap().push(arguments.clone());
        Box::pin(async {
            if self.fail {
                return Err(SearchFailure {
                    kind: "HTTPError".into(),
                    message: "拒绝".into(),
                    status: Some(403),
                    ..SearchFailure::default()
                });
            }
            Ok(AdapterSearch {
                torrents: vec![Map::from_iter([("title".to_owned(), json!("T"))])],
                ..AdapterSearch::default()
            })
        })
    }
    fn test_connection<'a>(
        &'a self,
        _access: &'a SiteAccess,
        site: &'a Value,
    ) -> Option<BoxFuture<'a, Result<(bool, String), String>>> {
        let legacy = site["legacy_cookie_test"] == true;
        Some(Box::pin(async move { Ok((legacy, "专站".to_owned())) }))
    }
    fn download_url(
        &self,
        _access: &SiteAccess,
        _site: &Value,
        torrent_id: &str,
    ) -> Option<String> {
        Some(format!("https://api.example.org/dl/{torrent_id}"))
    }
    fn parse_download_response(
        &self,
        status: Option<u16>,
        _payload: &Value,
        _params: &Map<String, Value>,
    ) -> Option<Result<String, String>> {
        Some(match status {
            Some(200) => Ok("https://x.example/a".into()),
            Some(204) => Ok(String::new()),
            _ => Err("拒绝".into()),
        })
    }
}

fn contract() -> Value {
    json!({"site_user_agent": null, "user_agent": "MP/1", "proxy": null})
}

fn build(pool: PgPool, registry: AdapterRegistry, http: &Arc<FakeHttp>) -> SiteAccess {
    let sites = Arc::<FakeSites>::default();
    let limiter = Arc::new(RequestRateLimiter::default());
    let base = access(
        pool,
        Arc::clone(http),
        sites,
        limiter,
        settings(&contract()),
    );
    base.with_adapters(registry)
}

fn lazy_pool() -> PgPool {
    sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgresql://nobody@127.0.0.1:1/none")
        .unwrap()
}

fn tnode() -> Value {
    json!({"id": 1, "name": "合成", "domain": "https://pt.example.org/", "parser": TNODE, "ua": "UA"})
}

/// 已知但尚未登记的专站解析器：明确失败，不发请求，也不退回通用解析。
#[tokio::test]
async fn unregistered_parser_is_reported() {
    let http = Arc::default();
    let access = build(lazy_pool(), AdapterRegistry::empty(), &http);
    let report = access
        .search_torrents(&tnode(), Some("x"), None, None, 0)
        .await;
    assert_eq!(report.outcome, SearchOutcome::Skipped);
    assert!(!report.attempted);
    assert_eq!(
        report.error.as_deref(),
        Some("合成 的专用解析器 TNodeSpider 尚不可用")
    );
    assert!(http.requests.lock().unwrap().is_empty());
    assert_eq!(access.search_page_size(&tnode(), None), None);
    let zhuque = json!({"domain": "https://zhuque.in/"});
    assert_eq!(
        access.test_adapter(&zhuque).await.unwrap(),
        Some((false, "站点适配器未提供连接检测能力".to_owned()))
    );
    let generic = json!({"domain": "https://pt.example.org/", "schema": "NexusPhp"});
    assert_eq!(access.test_adapter(&generic).await.unwrap(), None);
}

/// 登记后的适配器接管搜索、连接检测、检查点恢复与换票响应。
#[tokio::test]
async fn registered_adapter_takes_over() {
    let db = db::TestDb::create("site_access_ports").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let recorder = Arc::new(Recorder::default());
    let registry = AdapterRegistry::empty()
        .with(TNODE, Arc::clone(&recorder) as Arc<dyn SiteAdapter>)
        .with("Yema", Arc::new(Recorder::default()))
        .with(
            "Milkie",
            Arc::new(Recorder {
                fail: true,
                ..Recorder::default()
            }),
        );
    let access = build(pool.clone(), registry, &Arc::default());
    let link = "https://pt.example.org/t?a=1";
    for keyword in ["a:b", link] {
        let report = access
            .search_torrents(&tnode(), Some(keyword), None, Some("1"), 2)
            .await;
        assert_eq!(report.outcome, SearchOutcome::Success);
        assert_eq!(report.torrents[0]["site_ua"], "Adapter/1");
    }
    let keywords: Vec<_> = recorder
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|c| c.keyword.clone().unwrap())
        .collect();
    assert_eq!(keywords, ["a b", link]);

    let mut milkie = tnode();
    milkie["parser"] = json!("Milkie");
    let report = access.search_torrents(&milkie, None, None, None, 0).await;
    assert_eq!(report.outcome, SearchOutcome::Forbidden);
    assert_eq!(report.error.as_deref(), Some("拒绝"));
    assert_eq!(
        statistics(&pool).await,
        json!([{"domain": "example.org", "success": 2, "fail": 1, "lst_state": 1}])
    );

    // 域名绑定附带站点设置；旧资源的协议别名也能找到适配器。
    let yema = json!({"domain": "https://www.yemapt.org/"});
    let alias = json!({"domain": "https://pt.example.org/", "schema": "TNode"});
    assert_eq!(
        access.test_adapter(&yema).await.unwrap(),
        Some((true, "专站".to_owned()))
    );
    assert_eq!(
        access.test_adapter(&alias).await.unwrap(),
        Some((false, "专站".to_owned()))
    );

    let record = Map::from_iter([
        ("site".to_owned(), json!(1)),
        ("torrent_id".to_owned(), json!("39")),
    ]);
    let restored = access
        .restore_search_torrent(&tnode(), &record, false)
        .unwrap();
    assert_eq!(restored["enclosure"], "https://api.example.org/dl/39");

    let parse = |protocol: &str, status| {
        let params = Map::from_iter([("protocol".to_owned(), json!(protocol))]);
        access.parse_torrent_download_response(&params, Some(status), &Value::Null, None)
    };
    assert_eq!(parse("TNode", 200), Ok(Some("https://x.example/a".into())));
    assert_eq!(parse(TNODE, 500), Err("拒绝".into()));
    for (protocol, status) in [(TNODE, 204), ("mTorrent", 200)] {
        assert_eq!(
            parse(protocol, status),
            Err("站点换票响应解析器不可用".into())
        );
    }
    pool.close().await;
}

/// 资源服务没有启动时不能确认站点额度：不请求站点，也不计入站点统计。
#[tokio::test]
async fn missing_resources_never_reach_sites() {
    let db = db::TestDb::create("site_access_none").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO site (name, domain, url, render, is_active) \
         VALUES ('甲', 'example.org', 'https://pt.example.org/', 1, true)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let http = Arc::default();
    let offline = build(pool.clone(), AdapterRegistry::default(), &http).without_sites();
    let site = json!({"id": 1, "name": "合成", "domain": "https://pt.example.org/"});
    let report = offline.search_torrents(&site, None, None, None, 0).await;
    assert_eq!(report.outcome, SearchOutcome::Deferred);
    assert_eq!(
        report.error.as_deref(),
        Some("站点资源不可用：资源服务未启动")
    );
    assert_eq!(
        offline.test_site("example.org").await.unwrap(),
        (false, "站点资源不可用：资源服务未启动！".to_owned())
    );
    // 站点要用 FlareSolverr 打开却没有配置：明确说明，不改用普通请求，也不计入站点统计。
    let access = build(pool.clone(), AdapterRegistry::default(), &http)
        .with_browser(Arc::new(UnavailableBrowser));
    let (success, message) = access.test_site("example.org").await.unwrap();
    assert!(!success);
    assert_eq!(message, format!("{NOT_CONFIGURED}！"));
    assert!(http.requests.lock().unwrap().is_empty());
    assert_eq!(statistics(&pool).await, json!([]));
    pool.close().await;
}

/// 依次应答的本地 HTTP 服务，返回地址与收到的请求原文。
async fn serve(replies: Vec<String>) -> (String, tokio::task::JoinHandle<Vec<String>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let mut seen = Vec::new();
        for reply in replies {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut raw = Vec::new();
            loop {
                let mut chunk = [0; 4096];
                let count = stream.read(&mut chunk).await.unwrap();
                raw.extend_from_slice(&chunk[..count]);
                let text = String::from_utf8_lossy(&raw).to_lowercase();
                let Some(end) = text.find("\r\n\r\n") else {
                    continue;
                };
                let length = text
                    .split("content-length: ")
                    .nth(1)
                    .and_then(|t| t.split("\r\n").next())
                    .map_or(0, |n| n.parse::<usize>().unwrap());
                if raw.len() >= end + 4 + length {
                    break;
                }
            }
            seen.push(String::from_utf8(raw).unwrap());
            stream.write_all(reply.as_bytes()).await.unwrap();
        }
        seen
    });
    (base, task)
}

fn http_reply(status: &str, headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

#[tokio::test]
async fn http_site_sends_real_requests() {
    let (base, server) = serve(vec![
        http_reply("302 Found", "location: /next\r\n", ""),
        http_reply(
            "403 Forbidden",
            "content-type: text/html; charset=utf-8\r\n",
            "拒绝",
        ),
        http_reply("200 OK", "", "{}"),
    ])
    .await;
    let request = SiteRequest {
        url: format!("{base}/start"),
        cookie: Some("uid=1; pass=x".into()),
        ua: Some("UA/1".into()),
        params: vec![("a".into(), "1 2".into())],
        ..SiteRequest::default()
    };
    let response = open_get(&HttpSite, request.clone(), RedirectPolicy::Page)
        .await
        .unwrap();
    assert_eq!(
        (response.status, response.reason.as_str()),
        (403, "Forbidden")
    );
    assert_eq!(response.text, "拒绝");
    HttpSite
        .send(SiteRequest {
            post: true,
            params: Vec::new(),
            extra_headers: vec![("X-Requested-With".into(), "XMLHttpRequest".into())],
            body: SiteBody::Form(vec![
                ("ids[]".into(), "1".into()),
                ("ids[]".into(), "2".into()),
            ]),
            ..request
        })
        .await
        .unwrap();
    let seen = server.await.unwrap();
    assert!(seen[0].starts_with("GET /start?a=1+2 "), "{}", seen[0]);
    assert!(seen[1].starts_with("GET /next "), "{}", seen[1]);
    assert!(seen[2].starts_with("POST /start "), "{}", seen[2]);
    assert!(seen[2].ends_with("ids%5B%5D=1&ids%5B%5D=2"), "{}", seen[2]);
    for raw in &seen {
        let lower = raw.to_lowercase();
        assert!(lower.contains("user-agent: ua/1"), "{raw}");
        assert!(lower.contains("uid=1") && lower.contains("pass=x"), "{raw}");
    }
    assert!(
        seen[2]
            .to_lowercase()
            .contains("x-requested-with: xmlhttprequest")
    );
}

#[tokio::test]
async fn http_site_reports_failures() {
    let send = |url: &str| {
        HttpSite.send(SiteRequest {
            url: url.to_owned(),
            timeout: Some(2),
            ..SiteRequest::default()
        })
    };
    assert_eq!(send("http://[bad/").await, Err(HttpError::Invalid));
    assert_eq!(
        send("http://127.0.0.1:1/").await,
        Err(HttpError::NoResponse)
    );
}

/// 站点返回错误页、限流或人机验证页时报告失败，不当成“搜过了、没有结果”；限流后全站共用冷却，不再发请求。
#[tokio::test]
async fn error_pages_are_not_empty_results() {
    let db = db::TestDb::create("site_access_errors").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let site = json!({
        "id": 1, "name": "合成", "domain": "https://pt.example.org/",
        "search": {"paths": [{"path": "torrents.php"}], "params": {}},
        "torrents": {
            "list": {"selector": "table.torrents > tr"},
            "fields": {"title": {"selector": "a"}, "download": {"selector": "a", "attribute": "href"}},
        },
    });
    let rows = "<table class=\"torrents\"><tbody></tbody><tr><td><a href=\"download.php?id=1\">T</a></td></tr></table>";
    let empty = "<html><body><h1>503</h1></body></html>";
    let challenge = "<html><head><title>Just a moment...</title></head><body></body></html>";
    let search = async |status: u16, headers: Value, body: &str| {
        let http = Arc::new(FakeHttp::default());
        http.replies
            .lock()
            .unwrap()
            .push(json!({"status": status, "headers": headers, "body": body}));
        let access = build(pool.clone(), AdapterRegistry::default(), &http);
        let report = access.search_torrents(&site, None, None, None, 0).await;
        let again = access.search_torrents(&site, None, None, None, 0).await;
        let sent = http.requests.lock().unwrap().len();
        (
            report.outcome,
            report.torrents.len(),
            report.error.unwrap_or_default(),
            again.outcome,
            sent,
        )
    };
    let none = || json!({});
    for (status, body, outcome, message) in [
        (403, empty, SearchOutcome::Forbidden, "HTTP 403"),
        (502, empty, SearchOutcome::Error, "HTTP 502"),
        (503, empty, SearchOutcome::Error, "HTTP 503"),
        (503, challenge, SearchOutcome::Forbidden, "人机验证"),
        (200, challenge, SearchOutcome::Forbidden, "人机验证"),
    ] {
        let found = search(status, none(), body).await;
        assert_eq!((found.0, found.1), (outcome, 0), "{status} {found:?}");
        assert!(found.2.contains(message), "{status} {found:?}");
        assert!(found.4 == 2, "{status} {found:?}");
    }
    // 正常的空列表、翻过最后一页，以及用错误状态码返回的正常列表，都不算失败。
    for (status, body, count) in [
        (200, empty, 0),
        (404, empty, 0),
        (200, rows, 1),
        (503, rows, 1),
    ] {
        let found = search(status, none(), body).await;
        assert_eq!(
            (found.0, found.1),
            (SearchOutcome::Success, count),
            "{status} {found:?}"
        );
    }
    for (headers, seconds) in [
        (none(), 300),
        (json!({"retry-after": "90"}), 90),
        (json!({"retry-after": "5"}), 60),
        (json!({"retry-after": "86400"}), 3600),
        (json!({"retry-after": "Wed, 21 Oct 2015 07:28:00 GMT"}), 60),
        (json!({"retry-after": "soon"}), 300),
    ] {
        let found = search(429, headers, rows).await;
        assert_eq!(
            found,
            (
                SearchOutcome::RateLimited,
                0,
                format!("站点要求放慢访问（HTTP 429），暂停访问 {seconds} 秒"),
                SearchOutcome::Deferred,
                1
            )
        );
    }
    pool.close().await;
}
