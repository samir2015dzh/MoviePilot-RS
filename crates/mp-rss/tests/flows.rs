//! `contracts/rss/flows.json`：订阅抓取、链接获取、地址恢复、站点订阅与种子刷新的全过程对拍；另有缓存文件与并发刷新的测试。
//!
//! 站点 HTTP、浏览器与资源包换成与导出脚本相同的替身，媒体识别按名称查表。
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-site-access/tests/support/mod.rs"]
mod fakes;
#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use fakes::{Diff, FakeHttp, FakeSites};
use jiff::tz::TimeZone;
use mp_download::submission::{DownloadContext, TorrentInfo};
use mp_meta::{MediaType, MetaInfo, ParseOptions};
use mp_recognize::MediaInfo;
use mp_rss::feed::RssItem;
use mp_rss::torrents::{SiteRefresh, TorrentSnapshot};
use mp_rss::{
    CacheKind, CacheSettings, CandidateRecognizer, FetchOptions, Fetched, LinkRecovery, RssRuntime,
    TorrentsChain, helper,
};
use mp_site::throttle::{RequestRateLimiter, SiteRateConfig};
use mp_site_access::SiteAccess;
use mp_torrent::transport::BoxFuture;
use mp_torrent::{InvalidTorrentCache, TorrentFileCache};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use support::TestDb;

/// 契约里清空的媒体大字段。
const MEDIA: [&str; 20] = [
    "title",
    "year",
    "media_source",
    "media_id",
    "poster_path",
    "overview",
    "tmdb_info",
    "douban_info",
    "seasons",
    "genres",
    "season_info",
    "names",
    "actors",
    "directors",
    "production_companies",
    "production_countries",
    "spoken_languages",
    "networks",
    "next_episode_to_air",
    "episode_groups",
];

/// 按识别名或“来源:ID”查表的识别服务；`hook` 在识别标题时触发一次。
struct Table {
    media: Value,
    hook: OnceLock<TorrentsChain>,
    nested: Mutex<Vec<SiteRefresh>>,
    indexer: Value,
}

impl Table {
    fn new(media: Value) -> Self {
        Self {
            media,
            hook: OnceLock::new(),
            nested: Mutex::default(),
            indexer: Value::Null,
        }
    }

    fn find(&self, key: &str) -> Option<MediaInfo> {
        let fields = self.media.get(key)?.as_object()?;
        Some(MediaInfo::from_dict(fields).unwrap())
    }
}

impl CandidateRecognizer for Table {
    fn parse_options(&self) -> Arc<ParseOptions> {
        ParseOptions::default_shared()
    }

    fn recognize_by_meta<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        _: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        let found = self.find(&meta.name());
        Box::pin(async move {
            let first = self.nested.lock().unwrap().is_empty();
            if let Some(chain) = self.hook.get().filter(|_| first) {
                let nested = Box::pin(chain.refresh_site(&self.indexer, CacheKind::Spider)).await?;
                self.nested.lock().unwrap().push(nested);
            }
            Ok(found)
        })
    }

    fn recognize_media<'a>(
        &'a self,
        _: &'a mut MetaInfo,
        media_source: &'a str,
        media_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        let found = self.find(&format!("{media_source}:{media_id}"));
        Box::pin(async move { Ok(found) })
    }
}

/// 数字一律按浮点数比较：Python 的整数与浮点数相等。
fn norm(value: &Value) -> Value {
    match value {
        Value::Number(n) => json!(n.as_f64()),
        Value::Array(items) => items.iter().map(norm).collect(),
        Value::Object(map) => map.iter().map(|(k, v)| (k.clone(), norm(v))).collect(),
        // 导出脚本的替身以“地址无效”抛出请求异常，Rust 的 HTTP 端口有固定说明。
        Value::String(text) => json!(text.replace("站点请求地址或重定向目标无效", "地址无效")),
        _ => value.clone(),
    }
}

fn items(items: &[RssItem]) -> Value {
    items
        .iter()
        .map(|item| {
            let mut value = json!({
                "title": item.title, "enclosure": item.enclosure, "size": item.size,
                "description": item.description, "link": item.link, "pubdate": item.pubdate,
            });
            if let Some(nickname) = &item.nickname {
                value["nickname"] = json!(nickname);
            }
            value
        })
        .collect()
}

fn torrent(access: &SiteAccess, torrent: &TorrentInfo) -> Value {
    let mut fields = torrent.to_dict(jiff::Timestamp::now(), access.tz());
    fields.shift_remove("freedate_diff");
    Value::Object(fields)
}

fn context(access: &SiteAccess, context: &DownloadContext) -> Value {
    let meta = context.meta.as_ref().unwrap();
    let media = context.media.as_ref().unwrap();
    let mut fields = Map::new();
    fields.insert(
        "type".into(),
        json!(media.media_type().map(MediaType::as_str)),
    );
    for name in MEDIA {
        fields.insert(name.into(), media.get(name).cloned().unwrap_or_default());
    }
    json!({
        "torrent": torrent(access, context.torrent.as_ref().unwrap()),
        "meta": {
            "name": meta.name(), "type": meta.media_type.as_str(), "org_string": meta.org_string,
            "season_episode": meta.season_episode(), "resource_term": meta.resource_term(),
        },
        "media": fields,
        "media_recognize_fail_count": context.media_recognize_fail_count,
        "resource_source": context.resource_source,
        "match_source": context.match_source,
        "candidate_recognized": context.candidate_recognized,
        "media_info_is_target": context.media_info_is_target,
    })
}

fn titles(snapshot: &TorrentSnapshot) -> Value {
    snapshot
        .0
        .iter()
        .map(|(domain, contexts)| {
            let titles: Vec<_> = contexts
                .iter()
                .map(|c| c.torrent.as_ref().unwrap().title())
                .collect();
            (domain.clone(), json!(titles))
        })
        .collect::<Map<_, _>>()
        .into()
}

fn fact(result: &SiteRefresh) -> Value {
    let fact = &result.fact;
    json!({
        "id": fact.id, "name": fact.name, "status": fact.status, "attempted": fact.attempted,
        "retry_after": fact.retry_after.round(), "candidates": fact.candidates,
        "new_candidates": fact.new_candidates,
    })
}

fn options(value: &Value) -> FetchOptions {
    FetchOptions {
        proxy: value["proxy"].as_bool().unwrap_or(false),
        timeout: value["timeout"].as_i64(),
        ua: value["ua"].as_str().map(str::to_owned),
        rate: None,
    }
}

/// 临时目录（删除时清理）。
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("mp-rss-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn execute(pool: &PgPool, sql: String) {
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .execute(pool)
        .await
        .unwrap();
}

struct World {
    pool: PgPool,
    http: Arc<FakeHttp>,
    sites: Arc<FakeSites>,
    access: SiteAccess,
}

impl World {
    async fn new(pool: &PgPool, contract: &Value, scenario: &Value) -> Self {
        for table in ["site", "systemconfig"] {
            execute(pool, format!("TRUNCATE {table} RESTART IDENTITY")).await;
        }
        for statement in scenario["seed"].as_array().into_iter().flatten() {
            execute(pool, statement.as_str().unwrap().to_owned()).await;
        }
        if !scenario["rss_sites"].is_null() {
            sqlx::query("INSERT INTO systemconfig (key, value) VALUES ('RssSites', $1::json)")
                .bind(scenario["rss_sites"].to_string())
                .execute(pool)
                .await
                .unwrap();
        }
        let http = Arc::new(FakeHttp::default());
        let sites = Arc::new(FakeSites::default());
        let list = scenario["indexer_list"].as_array();
        *sites.list.lock().unwrap() = list.cloned().unwrap_or_default();
        *sites.indexers.lock().unwrap() = match list {
            None => scenario["indexers"]
                .as_object()
                .cloned()
                .unwrap_or_default(),
            Some(_) if scenario["missing"] == true => Map::new(),
            Some(list) => list
                .iter()
                .flat_map(|indexer| {
                    ["example.org", "second.test"]
                        .into_iter()
                        .filter(|d| indexer["domain"].as_str().unwrap().contains(d))
                        .map(|d| (d.to_owned(), indexer.clone()))
                })
                .collect(),
        };
        let mut deps = fakes::access(
            pool.clone(),
            Arc::clone(&http),
            Arc::clone(&sites),
            Arc::new(RequestRateLimiter::default()),
            fakes::settings(contract),
        )
        .into_deps();
        deps.tz = TimeZone::get("Asia/Shanghai").unwrap();
        Self {
            pool: pool.clone(),
            http,
            sites,
            access: SiteAccess::new(deps),
        }
    }

    fn reply(&self, step: &Value) {
        *self.http.replies.lock().unwrap() =
            step["replies"].as_array().cloned().unwrap_or_default();
        *self.sites.rendered.lock().unwrap() = step["rendered"].as_str().map(str::to_owned);
    }

    fn chain(&self, scenario: &Value, dir: &TempDir, table: Arc<Table>) -> TorrentsChain {
        let size = |name: &str, default: u64| {
            usize::try_from(scenario[name].as_u64().unwrap_or(default)).unwrap()
        };
        TorrentsChain {
            access: self.access.clone(),
            runtime: RssRuntime::default(),
            cache: TorrentFileCache::new(dir.0.clone()),
            invalid: InvalidTorrentCache::default(),
            recognizer: table,
            settings: CacheSettings {
                subscribe_mode: scenario["mode"].as_str().unwrap_or("spider").to_owned(),
                no_cache_site_key: scenario["no_cache"].as_str().unwrap_or("").to_owned(),
                refresh_batch_size: size("batch", 50),
                torrent_cache_size: size("capacity", 100),
            },
        }
    }

    async fn ensure(&self, scenario: &Value) -> Value {
        let now = Arc::new(Mutex::new(1000.0));
        let clock = Arc::clone(&now);
        let recovery = LinkRecovery::with_clock(move || *clock.lock().unwrap());
        let mut results = Vec::new();
        for step in scenario["steps"].as_array().unwrap() {
            *now.lock().unwrap() += step["advance"].as_f64().unwrap_or(0.0);
            if let Some(sql) = step["sql"].as_str() {
                execute(&self.pool, sql.to_owned()).await;
            }
            self.reply(step);
            let domain = step["domain"].as_str().unwrap_or("example.org");
            let found = recovery
                .ensure(&self.access, domain, step["expired"].as_str())
                .await;
            results.push(json!({
                "url": found.url, "items": found.items.as_deref().map(items),
                "message": found.message, "notify": found.notify,
            }));
        }
        results.into()
    }

    async fn refresh(&self, scenario: &Value, dir: &TempDir) -> Value {
        let table = Arc::new(Table::new(scenario["media"].clone()));
        let chain = self.chain(scenario, dir, table);
        chain.clear().await.unwrap();
        let mut results = Vec::new();
        for step in scenario["steps"].as_array().unwrap() {
            self.reply(step);
            for url in step["invalid"].as_array().into_iter().flatten() {
                chain.invalid.add_invalid(url.as_str().unwrap());
            }
            let events = Mutex::new(Vec::new());
            let progress = |value: f64, text: &str, data: Map<String, Value>| {
                events.lock().unwrap().push(json!([value, text, data]));
            };
            let selected: Vec<i64> = step["sites"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|id| id.as_i64().unwrap())
                .collect();
            let found = chain
                .refresh(
                    step["stype"].as_str().map(CacheKind::from_mode),
                    &selected,
                    Some(&progress),
                )
                .await
                .unwrap();
            let contexts: Map<String, Value> = found
                .iter()
                .map(|r| {
                    let list = r.contexts.iter().map(|c| context(&self.access, c));
                    (r.domain.clone(), list.collect())
                })
                .collect();
            results.push(json!({
                "events": events.into_inner().unwrap(),
                "facts": found.iter().map(fact).collect::<Vec<_>>(),
                "contexts": contexts,
                "cache": {
                    "spider": titles(&chain.torrents(CacheKind::Spider).await.unwrap()),
                    "rss": titles(&chain.torrents(CacheKind::Rss).await.unwrap()),
                },
            }));
        }
        results.into()
    }

    async fn run(&self, scenario: &Value, dir: &TempDir) -> Value {
        let text = |name: &str| scenario[name].as_str().unwrap();
        match text("kind") {
            "fetch" => {
                let mut options = options(&scenario["options"]);
                if scenario["options"].get("timeout").is_none() {
                    // `RssHelper.parse` 的参数默认值；生产调用总是传入站点配置。
                    options.timeout = Some(15);
                }
                let found = helper::fetch(&self.access, text("url"), &options).await;
                match found {
                    Fetched::Items(list) => items(&list),
                    Fetched::Expired => json!("expired"),
                    Fetched::Failed => json!("failed"),
                }
            }
            "link" => {
                let found = helper::site_link(
                    &self.access,
                    text("url"),
                    text("cookie"),
                    scenario["render"].as_bool().unwrap(),
                    &options(&scenario["options"]),
                )
                .await;
                match found {
                    Ok(link) => json!([link, ""]),
                    Err(message) => json!(["", message]),
                }
            }
            "ensure" => self.ensure(scenario).await,
            "rss" => {
                let table = Arc::new(Table::new(Value::Null));
                let found = self.chain(scenario, dir, table).rss("example.org").await;
                let found = found.unwrap();
                found.iter().map(|t| torrent(&self.access, t)).collect()
            }
            _ => self.refresh(scenario, dir).await,
        }
    }
}

/// 只列出不同的部分，便于阅读。
fn differences(path: &str, want: &Value, got: &Value, diff: &mut Diff) {
    match (want, got) {
        (Value::Object(a), Value::Object(b))
            if a.keys().all(|k| b.contains_key(k)) && a.len() == b.len() =>
        {
            for (key, value) in a {
                differences(&format!("{path}.{key}"), value, &b[key], diff);
            }
        }
        (Value::Array(a), Value::Array(b)) if a.len() == b.len() => {
            for (index, (x, y)) in a.iter().zip(b).enumerate() {
                differences(&format!("{path}[{index}]"), x, y, diff);
            }
        }
        _ => diff.eq(path, want, got),
    }
}

fn contract() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../contracts/rss/flows.json"
    );
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

#[tokio::test]
async fn matches_python_contract() {
    let contract = contract();
    let db = TestDb::create("rss_flows").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let dir = TempDir::new("flows");
    let mut diff = Diff::default();
    for scenario in contract["scenarios"].as_array().unwrap() {
        let name = format!(
            "{}/{}",
            scenario["kind"].as_str().unwrap(),
            scenario["name"].as_str().unwrap()
        );
        // 前四站官方后来换了配方，见 `recipes_follow_current_pages`；
        // 站点返回 429 本仓按限流处理，见 `throttled_sites_are_left_alone`。
        let changed = [
            "link/pttime",
            "link/ourbits",
            "link/monika",
            "link/audiences",
            "refresh/rate_limited",
        ];
        if changed.contains(&name.as_str()) {
            continue;
        }
        let mut scenario = scenario.clone();
        if name == "refresh/forbidden" {
            // 原版只记成普通错误，本仓写明是被拒绝。
            scenario["result"][0]["facts"][0]["status"] = json!("forbidden");
        }
        let scenario = &scenario;
        let world = World::new(&pool, &contract, scenario).await;
        world.reply(scenario);
        let result = world.run(scenario, &dir).await;
        let mut check = |part: &str, want: &Value, got: &Value| {
            differences(
                &format!("{name} {part}"),
                &norm(want),
                &norm(got),
                &mut diff,
            );
        };
        check("结果", &scenario["result"], &result);
        let requests = Value::Array(world.http.requests.lock().unwrap().clone());
        check("请求", &scenario["requests"], &requests);
        let renders = Value::Array(world.sites.renders.lock().unwrap().clone());
        check("浏览器", &scenario["renders"], &renders);
        let rss: Vec<Option<String>> = sqlx::query_scalar("SELECT rss FROM site ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
        check("地址", &scenario["rss"], &json!(rss));
    }
    diff.finish();
}

/// 站点返回 429：记成限流并说明要等多久，等待期间不再请求。
#[tokio::test]
async fn throttled_sites_are_left_alone() {
    let contract = contract();
    let scenario = scenario(&contract, "rate_limited");
    let db = TestDb::create("rss_throttled").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let dir = TempDir::new("throttled");
    let world = World::new(&pool, &contract, scenario).await;
    let steps = world.refresh(scenario, &dir).await;
    let fact = |step: usize| &steps[step]["facts"][0];
    assert_eq!(fact(0)["status"], "rate_limited", "{steps}");
    assert_eq!(fact(0)["retry_after"], 300.0, "{steps}");
    assert_eq!(fact(1)["status"], "deferred", "{steps}");
    assert_eq!(fact(1)["attempted"], false, "{steps}");
    assert_eq!(world.http.requests.lock().unwrap().len(), 1);
}

/// 取 RSS 遵守站点的访问频率设置：额度要等太久就不请求；站点返回 429 后暂停访问。
#[tokio::test]
async fn feeds_respect_site_limits() {
    let contract = contract();
    let db = TestDb::create("rss_limits").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let url = "https://pt.example.org/torrentrss.php?passkey=FAKE";
    let run = async |rate: SiteRateConfig, replies: Vec<Value>| {
        let world = World::new(&pool, &contract, &contract["scenarios"][0]).await;
        *world.http.replies.lock().unwrap() = replies;
        let options = FetchOptions {
            rate: Some(rate),
            ..FetchOptions::default()
        };
        let first = helper::fetch(&world.access, url, &options).await;
        let second = helper::fetch(&world.access, url, &options).await;
        let link = helper::site_link(
            &world.access,
            "https://pt.example.org/",
            "uid=1",
            false,
            &options,
        );
        let link = link.await.unwrap_err();
        let sent = world.http.requests.lock().unwrap().len();
        (first, second, link, sent)
    };
    let feed = "<rss version=\"2.0\"><channel><title>x</title></channel></rss>";
    let page = |status: u16, body: &str| json!({"status": status, "headers": {"content-type": "text/xml"}, "body": body});
    let limited = SiteRateConfig {
        id: Some(1),
        limit_interval: Some(3600),
        limit_count: Some(1),
        ..SiteRateConfig::default()
    };
    let (first, second, link, sent) = run(limited, vec![page(200, feed)]).await;
    assert_eq!(
        (first, second),
        (Fetched::Items(Vec::new()), Fetched::Failed)
    );
    assert!(link.contains("站点限流"), "{link}");
    assert_eq!(sent, 1);
    let open = SiteRateConfig {
        id: Some(1),
        ..SiteRateConfig::default()
    };
    let (first, second, link, sent) = run(open, vec![page(429, "")]).await;
    assert_eq!((first, second), (Fetched::Failed, Fetched::Failed));
    assert!(link.contains("HTTP 429"), "{link}");
    assert_eq!(sent, 1);
}

/// 各站按现在的页面取 RSS 地址（官方 940c3e995 的例子）：先取令牌再提交、用浏览器打开、直接读取页面。
#[tokio::test]
async fn recipes_follow_current_pages() {
    let contract = contract();
    let db = TestDb::create("rss_recipes").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let page =
        |body: &str| json!({"status": 200, "headers": {"content-type": "text/html"}, "body": body});
    let run = async |url: &str, replies: Vec<Value>, rendered: Option<&str>| {
        let world = World::new(&pool, &contract, &contract["scenarios"][0]).await;
        *world.http.replies.lock().unwrap() = replies;
        *world.sites.rendered.lock().unwrap() = rendered.map(str::to_owned);
        let options = FetchOptions::default();
        let link = helper::site_link(&world.access, url, "uid=1", false, &options).await;
        let requests = world.http.requests.lock().unwrap().clone();
        let renders = world.sites.renders.lock().unwrap().len();
        (link, requests, renders)
    };
    let feed = "https://ourbits.club/torrentrss.php?passkey=FAKE&rows=10";
    let html = format!(
        "<a href=\"{feed}\" id=\"link\" class=\"gen_rsslink\">RSS</a>\
         <a href=\"{feed}&linktype=dl\" id=\"dl_link\" class=\"gen_rsslink\">BT</a>"
    );
    let (link, requests, renders) = run("https://ourbits.club/", Vec::new(), Some(&html)).await;
    assert_eq!(link.unwrap(), format!("{feed}&linktype=dl"));
    assert_eq!((requests.len(), renders), (0, 1));

    for (url, field) in [
        ("https://ubits.club/", "_token"),
        ("https://u2.dmhy.org/", "_csrf"),
    ] {
        let form = format!(
            "<form method=\"post\" action=\"getrss.php\">\
             <input type=\"hidden\" name=\"{field}\" value=\" FAKETOKEN \"/></form>"
        );
        let result =
            "<a class=\"faqlink\" href=\"/torrentrss.php?passkey=FAKE&linktype=dl\">BT</a>";
        let (link, requests, _) = run(url, vec![page(&form), page(result)], None).await;
        assert_eq!(
            link.unwrap(),
            format!("{url}torrentrss.php?passkey=FAKE&linktype=dl")
        );
        assert_eq!(requests[0]["method"], "GET");
        assert_eq!(requests[1]["method"], "POST");
        let fields = requests[1]["body"]["form"].as_array().unwrap();
        assert!(fields.contains(&json!([field, "FAKETOKEN"])), "{fields:?}");
        assert!(fields.contains(&json!(["showrows", "50"])), "{fields:?}");
        // 没有令牌时不提交缺少令牌的表单。
        let (link, requests, _) = run(url, vec![page("<form></form>")], None).await;
        assert_eq!(link.unwrap_err(), format!("获取RSS链接失败：{url}"));
        assert_eq!(requests.len(), 1);
    }

    for (url, method, body, want) in [
        (
            "https://audiences.me/",
            "POST",
            "<button data-rss-key=\"latest\" data-rss-dl=\"0\" data-rss-copy-text=\"https://audiences.me/a\">RSS</button>\
             <button data-rss-key=\"latest\" data-rss-dl=\"1\" \
             data-rss-copy-text=\"https://audiences.me/torrentrss.php?linktype=dl&rsskey=FAKE\">BT</button>",
            "https://audiences.me/torrentrss.php?linktype=dl&rsskey=FAKE",
        ),
        (
            "https://www.pttime.org/",
            "POST",
            "<span class=\"ccopy btn\" data-v=\"https://www.pttime.org/torrentrss.php?linktype=dl&passkey=FAKE\">复制</span>",
            "https://www.pttime.org/torrentrss.php?linktype=dl&passkey=FAKE",
        ),
        (
            "https://et8.org/",
            "POST",
            "<a href=\"https://et8.org/torrentrss.php?passkey=FAKE\">RSS</a>\
             <a href=\"https://et8.org/torrentrss.php?linktype=dl&passkey=FAKE\">BT</a>",
            "https://et8.org/torrentrss.php?linktype=dl&passkey=FAKE",
        ),
        (
            "https://monikadesign.uk/",
            "GET",
            "<a href=\"https://anime-no-index.com/rss/12.FAKE\">RSS All Torrents Exclude Adult</a>\
             <a href=\"https://anime-no-index.com/rss/13.FAKE\">R全站 . RSS All Torrents</a>\
             <a href=\"https://monikadesign.uk/rss/13/edit\">编辑</a>",
            "https://anime-no-index.com/rss/13.FAKE",
        ),
        (
            "https://jpopsuki.eu/",
            "GET",
            "<link rel=\"alternate\" href=\"feeds.php?feed=torrents_all&user=1&auth=FAKE\">",
            "https://jpopsuki.eu/feeds.php?feed=torrents_all&user=1&auth=FAKE",
        ),
        (
            "https://www.uhddolby.com/",
            "POST",
            "<a class=\"faqlink\" href=\"https://www.uhddolby.com/torrentrss.php?exp=180&passkey=FAKE\">RSS</a>",
            "https://www.uhddolby.com/torrentrss.php?exp=180&passkey=FAKE",
        ),
    ] {
        let (link, requests, _) = run(url, vec![page(body)], None).await;
        assert_eq!(link.as_deref(), Ok(want), "{url}");
        assert_eq!(requests[0]["method"], method, "{url}");
    }
}

/// 站点要用 `FlareSolverr` 打开却没有配置（#118）：说明原因，不改用普通请求；只能这样打开的站点不提示去关开关。
#[tokio::test]
async fn pages_that_need_flaresolverr_say_so() {
    let contract = contract();
    let scenario = &contract["scenarios"][0];
    let db = TestDb::create("rss_solver").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let world = World::new(&pool, &contract, scenario).await;
    let access = world.access.clone();
    let access = access.with_browser(Arc::new(mp_site_access::UnavailableBrowser));
    let link = async |url: &str, render: bool| {
        let options = FetchOptions::default();
        helper::site_link(&access, url, "uid=1; pass=FAKE", render, &options).await
    };
    let reason = link("https://pt.example.org/", true).await.unwrap_err();
    assert!(
        reason.contains(mp_site_access::flaresolverr::NOT_CONFIGURED),
        "{reason}"
    );
    let reason = link("https://zhuque.in/", false).await.unwrap_err();
    assert!(
        reason.contains("只能用 FlareSolverr 打开") && !reason.contains("关闭"),
        "{reason}"
    );
    assert!(world.http.requests.lock().unwrap().is_empty());
}

/// 契约里名为 `name` 的刷新场景。
fn scenario<'a>(contract: &'a Value, name: &str) -> &'a Value {
    contract["scenarios"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["kind"] == "refresh" && s["name"] == name)
        .unwrap()
}

#[tokio::test]
async fn concurrent_refresh_of_one_site_is_deferred() {
    let contract = contract();
    let scenario = scenario(&contract, "spider");
    let db = TestDb::create("rss_deferred").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let dir = TempDir::new("deferred");
    let world = World::new(&pool, &contract, scenario).await;
    world.reply(&scenario["steps"][0]);
    let indexer = scenario["indexer_list"][0].clone();
    let table = Arc::new(Table {
        indexer: indexer.clone(),
        ..Table::new(scenario["media"].clone())
    });
    let chain = world.chain(scenario, &dir, Arc::clone(&table));
    table.hook.set(chain.clone()).unwrap();
    let outer = chain
        .refresh_site(&indexer, CacheKind::Spider)
        .await
        .unwrap();
    assert_eq!(outer.contexts.len(), 3);
    let sent = world.http.requests.lock().unwrap().len();
    let nested = table.nested.lock().unwrap().pop().unwrap();
    assert_eq!(nested.fact.status, "deferred");
    assert!(!nested.fact.attempted);
    assert!(nested.contexts.is_empty());
    // 许可随第一次刷新结束释放，之后可以再次刷新。
    world.reply(&scenario["steps"][0]);
    table.nested.lock().unwrap().push(nested);
    let again = chain
        .refresh_site(&indexer, CacheKind::Spider)
        .await
        .unwrap();
    assert!(again.fact.attempted);
    assert!(world.http.requests.lock().unwrap().len() > sent);
}

/// 匹配阶段重新识别的结论写回缓存：只改标题与副标题没变的条目，下一次刷新保留。
#[tokio::test]
async fn recognition_results_are_written_back() {
    let contract = contract();
    let scenario = scenario(&contract, "spider");
    let db = TestDb::create("rss_remember").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let dir = TempDir::new("remember");
    let world = World::new(&pool, &contract, scenario).await;
    world.reply(&scenario["steps"][0]);
    let table = Arc::new(Table::new(scenario["media"].clone()));
    let chain = world.chain(scenario, &dir, table);
    let found = chain.refresh(None, &[], None).await.unwrap();
    let contexts = &found[0].contexts;
    let unknown = contexts.iter().find(|c| !c.candidate_recognized).unwrap();
    let known = contexts.iter().find(|c| c.candidate_recognized).unwrap();
    let kind = CacheKind::Spider;
    let mut failed = unknown.clone();
    failed.media_recognize_fail_count = 3;
    let saved = chain
        .remember_recognition(std::slice::from_ref(&failed), kind)
        .await;
    assert_eq!(saved, Ok(1));
    // 没有变化时不重写文件。
    let saved = chain
        .remember_recognition(std::slice::from_ref(&failed), kind)
        .await;
    assert_eq!(saved, Ok(0));
    // 期间换了标题的资源不沿用旧结论。
    let mut renamed = known.clone();
    renamed.media_recognize_fail_count = 3;
    renamed
        .torrent
        .as_mut()
        .unwrap()
        .set("title", json!("Other.2026"));
    assert_eq!(chain.remember_recognition(&[renamed], kind).await, Ok(0));
    world.reply(&scenario["steps"][0]);
    let again = chain.refresh(None, &[], None).await.unwrap();
    let count = |title: Option<String>| {
        let mut items = again[0].contexts.iter();
        let same = items.find(|c| c.torrent.as_ref().unwrap().title() == title);
        same.unwrap().media_recognize_fail_count
    };
    assert_eq!(count(unknown.torrent.as_ref().unwrap().title()), 3);
    assert_eq!(count(known.torrent.as_ref().unwrap().title()), 0);
}

/// 站点首页没有变化时不重写缓存文件；有变化时写入。
#[tokio::test]
async fn unchanged_resources_are_not_written_again() {
    let contract = contract();
    let scenario = scenario(&contract, "spider");
    let db = TestDb::create("rss_unchanged").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let dir = TempDir::new("unchanged");
    let world = World::new(&pool, &contract, scenario).await;
    let table = Arc::new(Table::new(scenario["media"].clone()));
    let chain = world.chain(scenario, &dir, table);
    let newest = || {
        let mut pending = vec![dir.0.clone()];
        let mut times = Vec::new();
        while let Some(path) = pending.pop() {
            for entry in std::fs::read_dir(path).unwrap().flatten() {
                let meta = entry.metadata().unwrap();
                if meta.is_dir() {
                    pending.push(entry.path());
                } else {
                    times.push(meta.modified().unwrap());
                }
            }
        }
        times.into_iter().max()
    };
    let step = &scenario["steps"][0];
    let changed =
        serde_json::from_str(&step.to_string().replace("Movie.One", "Movie.Two")).unwrap();
    let refresh = async |step: &Value| {
        world.reply(step);
        chain.refresh(None, &[], None).await.unwrap();
        newest()
    };
    let first = refresh(step).await;
    assert!(first.is_some());
    let contexts = chain.torrents(CacheKind::Spider).await.unwrap();
    assert_eq!(refresh(step).await, first);
    assert_eq!(chain.torrents(CacheKind::Spider).await.unwrap(), contexts);
    assert_ne!(refresh(&changed).await, first);
}

#[tokio::test]
async fn cache_file_round_trips_and_tolerates_foreign_content() {
    let contract = contract();
    let scenario = scenario(&contract, "spider");
    let db = TestDb::create("rss_cache").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let dir = TempDir::new("cache");
    let world = World::new(&pool, &contract, scenario).await;
    world.reply(&scenario["steps"][0]);
    let table = Arc::new(Table::new(scenario["media"].clone()));
    let chain = world.chain(scenario, &dir, table);
    let found = chain.refresh(None, &[], None).await.unwrap();
    let render = |contexts: &[DownloadContext]| -> Vec<Value> {
        contexts.iter().map(|c| context(&world.access, c)).collect()
    };
    let cached = chain.torrents(CacheKind::Spider).await.unwrap();
    assert_eq!(
        render(cached.get("example.org").unwrap()),
        render(&found[0].contexts)
    );
    // Python 写下的 pickle 与其他内容当作空缓存。
    for content in [b"\x80\x05}q\x00.".as_slice(), b"{\"example.org\": 1}", b""] {
        chain.cache.set("__torrents_cache__", content).unwrap();
        assert_eq!(chain.torrents(CacheKind::Spider).await.unwrap().count(), 0);
    }
}
