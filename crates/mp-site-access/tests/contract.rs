//! 工单 #67 的索引器模块与站点访问契约回放。
//!
//! `contracts/site_access/units.json` 与 `flows.json` 由 `scripts/export_site_access_contract.py` 在 Python 版上导出，
//! 站点定义、页面与凭据都是合成的。流程场景需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#![allow(clippy::too_many_lines)]

#[path = "../../mp-db/tests/support/mod.rs"]
mod db;
mod support;

use std::path::PathBuf;
use std::sync::Arc;

use mp_meta::MediaType;
use mp_site::throttle::RequestRateLimiter;
use mp_site_access::http::{redirect_keeps_credentials, url_origin_for_log};
use mp_site_access::module::{classify_failure, clear_search_text, resource_ref};
use mp_site_access::{SearchFailure, SiteAccess, page, protocol};
use mp_torrent::resource::{
    IndirectDownloadResolver, IndirectError, SignedTorrentRefresher, TorrentSource,
};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use support::{FakeHttp, FakeSites, access, mask_time, settings, statistics};

fn contract(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/site_access")
        .join(format!("{name}.json"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn text(value: &Value) -> Option<&str> {
    value.as_str()
}

/// 逐项比较并汇总差异。
#[derive(Default)]
struct Diff(Vec<String>);

impl Diff {
    fn eq(&mut self, label: &str, want: &Value, got: &Value) {
        if want != got {
            self.0.push(format!("{label}\n  期望 {want}\n  实际 {got}"));
        }
    }
    fn finish(self) {
        assert!(
            self.0.is_empty(),
            "{} 处与 Python 契约不一致：\n{}",
            self.0.len(),
            self.0.join("\n")
        );
    }
}

/// 不访问数据库的站点访问（连接池惰性创建，不会真的连接）。
fn offline(contract: &Value) -> SiteAccess {
    access(
        sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgresql://nobody@127.0.0.1:1/none")
            .unwrap(),
        Arc::default(),
        Arc::default(),
        Arc::new(RequestRateLimiter::default()),
        settings(contract),
    )
}

#[tokio::test]
async fn units_match_python_contract() {
    let contract = contract("units");
    let access = offline(&contract);
    let mut diff = Diff::default();
    let cases = |name: &str| contract[name].as_array().unwrap().clone();
    for case in cases("pages") {
        let html = text(&case["html"]).unwrap();
        let got = json!({"html": html, "logged_in": page::is_logged_in(html), "challenge": page::under_challenge(html)});
        diff.eq("page", &case, &got);
    }
    for case in cases("page_urls") {
        let got = page::resolve_page_url(
            text(&case["url"]).unwrap(),
            text(&case["path"]).unwrap_or_default(),
        )
        .unwrap();
        diff.eq(&format!("page_url {case}"), &case["result"], &json!(got));
    }
    for case in cases("header_values") {
        let got = page::is_valid_http_header_value(text(&case["value"]).unwrap());
        diff.eq(&format!("header {case}"), &case["valid"], &json!(got));
    }
    for case in cases("identities") {
        let got = protocol::torrent_resource_identity(&resource_ref(
            case["torrent"].as_object().unwrap(),
        ))
        .map(|(site, id)| json!([site, id]));
        diff.eq(&format!("identity {case}"), &case["result"], &json!(got));
    }
    for case in cases("expiring") {
        let got = protocol::is_expiring_download_url(text(&case["url"]));
        diff.eq(&format!("expiring {case}"), &case["result"], &json!(got));
    }
    for case in cases("download_responses") {
        let got = access.parse_torrent_download_response(
            case["params"].as_object().unwrap(),
            case["status"].as_u64().map(|s| u16::try_from(s).unwrap()),
            &case["payload"],
            text(&case["text"]),
        );
        let got = match got {
            Ok(url) => json!({"value": url}),
            Err(message) => json!({"error": "ValueError", "message": message}),
        };
        diff.eq(&format!("response {case}"), &case["result"], &got);
    }
    for case in cases("encrypt") {
        let iv: [u8; 16] = std::array::from_fn(|i| u8::try_from(i).unwrap());
        let got = protocol::encrypt_site_payload_with_iv(
            text(&case["data"]).unwrap(),
            text(&case["key"]).unwrap().as_bytes(),
            &iv,
        );
        let got = match got {
            Ok(value) => json!({"value": value}),
            Err(error) => json!({"error": "ValueError", "message": error.to_string()}),
        };
        diff.eq(&format!("encrypt {case}"), &case["result"], &got);
    }
    for case in cases("music_only") {
        let got = protocol::is_music_only_indexer(&case["indexer"]);
        diff.eq(&format!("music {case}"), &case["result"], &json!(got));
    }
    for case in cases("keywords") {
        let got = clear_search_text(text(&case["text"]).unwrap());
        diff.eq(&format!("keyword {case}"), &case["result"], &json!(got));
    }
    for case in cases("failures") {
        let error = text(&case["kind"]).map(|kind| SearchFailure {
            kind: kind.to_owned(),
            message: text(&case["message"]).unwrap().to_owned(),
            status: case["status"].as_u64().map(|s| u16::try_from(s).unwrap()),
            rate_limited: kind == "RateLimitExceededException",
            timeout: kind == "TimeoutError",
        });
        let got = classify_failure(error.as_ref()).as_str();
        diff.eq(&format!("failure {case}"), &case["result"], &json!(got));
    }
    for case in cases("page_sizes") {
        let got = access.search_page_size(&case["site"], text(&case["keyword"]));
        diff.eq(&format!("page_size {case}"), &case["result"], &json!(got));
    }
    for case in cases("restores") {
        let got = access
            .restore_search_torrent(
                &case["site"],
                case["record"].as_object().unwrap(),
                case["allow_missing"].as_bool().unwrap(),
            )
            .map(|torrent| {
                [
                    "title",
                    "enclosure",
                    "site_cookie",
                    "site_ua",
                    "site_proxy",
                    "site_downloader",
                ]
                .into_iter()
                .map(|k| (k.to_owned(), torrent.get(k).cloned().unwrap_or(Value::Null)))
                .collect::<Map<_, _>>()
            });
        diff.eq(&format!("restore {case}"), &case["result"], &json!(got));
    }
    for case in cases("origins") {
        let got = url_origin_for_log(text(&case["url"]).unwrap());
        diff.eq(&format!("origin {case}"), &case["result"], &json!(got));
    }
    for case in cases("redirects") {
        let got = redirect_keeps_credentials(
            text(&case["source"]).unwrap(),
            text(&case["target"]).unwrap(),
        );
        diff.eq(&format!("redirect {case}"), &case["result"], &json!(got));
    }
    diff.finish();
}

/// 随机 IV 的载荷与固定 IV 的格式一致，且每次不同。
#[test]
fn encrypt_uses_fresh_iv() {
    let key = b"0123456789abcdef";
    let first = protocol::encrypt_site_payload("载荷", key).unwrap();
    assert_ne!(first, protocol::encrypt_site_payload("载荷", key).unwrap());
}

async fn search(access: &SiteAccess, site: &Value, call: &Value) -> Value {
    let mtype = text(&call["mtype"]).map(|m| match m {
        "movie" => MediaType::Movie,
        _ => MediaType::Tv,
    });
    let report = access
        .search_torrents(
            site,
            text(&call["keyword"]),
            mtype,
            text(&call["cat"]),
            call["page"].as_i64().unwrap_or(0),
        )
        .await;
    let now = jiff::Timestamp::now();
    let tz = jiff::tz::TimeZone::system();
    let torrents: Vec<Value> = report
        .torrents
        .iter()
        .map(|torrent| {
            let mut fields =
                mp_download::submission::TorrentInfo::from_dict(torrent).to_dict(now, &tz);
            fields.shift_remove("freedate_diff");
            Value::Object(fields)
        })
        .collect();
    json!({
        "torrents": torrents,
        "attempted": report.attempted,
        "outcome": report.outcome.as_str(),
        "error": report.error.map(|e| mask_time(&e)),
        "raw_count": report.raw_count,
    })
}

async fn refresh(access: &SiteAccess, torrent: &Value) -> Value {
    let field = |name: &str| text(&torrent[name]).map(str::to_owned);
    let mut source = TorrentSource {
        resource: resource_ref(torrent.as_object().unwrap()),
        title: field("title").unwrap(),
        site_cookie: field("site_cookie"),
        site_ua: field("site_ua"),
        site_proxy: torrent["site_proxy"].as_bool().unwrap(),
    };
    let refreshed = access.refresh(&mut source).await;
    json!({"refreshed": refreshed, "torrent": {
        "site": source.resource.site, "title": source.title, "page_url": source.resource.page_url,
        "enclosure": source.resource.enclosure, "site_cookie": source.site_cookie,
        "site_ua": source.site_ua, "site_proxy": source.site_proxy,
    }})
}

async fn prepare(pool: &PgPool, scenario: &Value) {
    let mut statements = vec![
        "TRUNCATE site RESTART IDENTITY".to_owned(),
        "TRUNCATE sitestatistic RESTART IDENTITY".to_owned(),
    ];
    if let Some(seed) = scenario["seed"].as_array() {
        statements.extend(seed.iter().map(|s| s.as_str().unwrap().to_owned()));
    }
    for statement in statements {
        sqlx::query(sqlx::AssertSqlSafe(statement))
            .execute(pool)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn flows_match_python_contract() {
    let contract = contract("flows");
    let db = db::TestDb::create("site_access").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let mut diff = Diff::default();
    for scenario in contract["scenarios"].as_array().unwrap() {
        let kind = text(&scenario["kind"]).unwrap();
        let name = format!("{kind}/{}", text(&scenario["name"]).unwrap());
        prepare(&pool, scenario).await;
        let http = Arc::new(FakeHttp::default());
        *http.replies.lock().unwrap() = scenario["replies"].as_array().unwrap().clone();
        let sites = Arc::new(FakeSites::default());
        if let Some(check) = scenario["check"].as_array() {
            *sites.check.lock().unwrap() =
                (check[0] == true, check[1].as_str().unwrap().to_owned());
        }
        *sites.rendered.lock().unwrap() = scenario["rendered"].as_str().map(str::to_owned);
        sites
            .indexers
            .lock()
            .unwrap()
            .insert("example.org".into(), scenario["indexer"].clone());
        if let Some(list) = scenario["indexers"].as_array() {
            *sites.list.lock().unwrap() = list.clone();
        }
        let access = access(
            pool.clone(),
            Arc::clone(&http),
            Arc::clone(&sites),
            Arc::new(RequestRateLimiter::default()),
            settings(&contract),
        );
        let mut results = Vec::new();
        match kind {
            "search" => {
                for call in scenario["calls"].as_array().unwrap() {
                    results.push(search(&access, &scenario["site"], call).await);
                }
            }
            "connection" => {
                let (success, message) = access
                    .test_site(text(&scenario["url"]).unwrap())
                    .await
                    .unwrap();
                results.push(json!([success, message]));
            }
            "indirect" => {
                for call in scenario["calls"].as_array().unwrap() {
                    let result = access
                        .resolve(
                            text(&call["url"]).unwrap(),
                            text(&call["ua"]),
                            text(&call["cookie"]),
                            call["site_id"].as_i64(),
                        )
                        .await;
                    results.push(match result {
                        Ok(url) => json!({"value": url}),
                        Err(IndirectError::Failed(message)) => {
                            json!({"error": "ValueError", "message": message})
                        }
                        Err(IndirectError::RateLimited(message)) => {
                            json!({"error": "RateLimitExceededException", "message": mask_time(&message)})
                        }
                    });
                }
            }
            _ => results.push(refresh(&access, &scenario["torrent"]).await),
        }
        for (index, (want, got)) in scenario["results"]
            .as_array()
            .unwrap()
            .iter()
            .zip(&results)
            .enumerate()
        {
            diff.eq(&format!("{name}#{index} 结果"), want, got);
        }
        let requests = Value::Array(http.requests.lock().unwrap().clone());
        diff.eq(&format!("{name} 请求"), &scenario["requests"], &requests);
        let checked = json!(*sites.checked.lock().unwrap());
        diff.eq(&format!("{name} 流控检查"), &scenario["checked"], &checked);
        let renders = Value::Array(sites.renders.lock().unwrap().clone());
        diff.eq(&format!("{name} 渲染"), &scenario["renders"], &renders);
        let stats = statistics(&pool).await;
        diff.eq(&format!("{name} 统计"), &scenario["statistics"], &stats);
    }
    pool.close().await;
    diff.finish();
}
