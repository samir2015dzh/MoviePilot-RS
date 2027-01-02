//! `NexusPHP` 用户数据里契约没有覆盖的页面：脚本翻页的做种列表与北洋园。页面与账号都是合成的。

#[path = "../../mp-db/tests/support/mod.rs"]
mod db;
mod support;

use std::sync::Arc;

use mp_site::throttle::RequestRateLimiter;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use support::{FakeHttp, FakeSites, access, settings};

const LIST: &str = "getusertorrentlistajax.php?userid=123&type=seeding";
const GB: i64 = 1 << 30;

async fn pool(name: &str) -> (db::TestDb, PgPool) {
    let database = db::TestDb::create(name).await;
    let pool = database.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    (database, pool)
}

/// 按 `pages`（路径到页面）刷新一次，返回用户数据与请求过的路径。
async fn refresh(pool: &PgPool, site: Value, pages: &[(&str, &str)]) -> (Value, Vec<String>) {
    let base = site["url"].as_str().unwrap().to_owned();
    let http = Arc::new(FakeHttp::default());
    *http.routes.lock().unwrap() = pages
        .iter()
        .map(|(path, body)| {
            let reply = json!([{"status": 200, "headers": {}, "body": body}]);
            (format!("{base}{path}"), reply)
        })
        .collect::<Map<_, _>>();
    let contract = json!({"site_user_agent": null, "user_agent": "MP/1", "proxy": null});
    let access = access(
        pool.clone(),
        Arc::clone(&http),
        Arc::<FakeSites>::default(),
        Arc::new(RequestRateLimiter::default()),
        settings(&contract),
    );
    let data = access.refresh_userdata(&site).await.unwrap();
    let requests = http.requests.lock().unwrap();
    let paths = requests
        .iter()
        .map(|r| r["url"].as_str().unwrap().replace(&base, ""))
        .collect();
    (Value::Object(data), paths)
}

/// 做种列表：每个字符一行，数字是种子编号，`-` 没有详情链接；`action` 是翻页链接的脚本。
fn rows(ids: &str, action: &str) -> String {
    let rows: Vec<String> = ids
        .chars()
        .map(|id| {
            let title = if id == '-' {
                "种子".to_owned()
            } else {
                format!(r#"<a href="details.php?id={id}&amp;hit=1">种子</a>"#)
            };
            format!("<tr><td>{title}</td><td>分类</td><td>1 GB</td><td><b><a>3</a></b></td></tr>")
        })
        .collect();
    let rows = rows.concat();
    let link = if action.is_empty() {
        String::new()
    } else {
        let action = action.replace('"', "&quot;");
        format!(r#"<a href="javascript:{action}">下一页</a>"#)
    };
    format!(r#"<table class="torrents"><tr><td>标题</td></tr>{rows}</table>{link}"#)
}

fn next(page: u32) -> String {
    format!("getusertorrentlistajax(123,'seeding','ka1',{page})")
}

async fn seeding(pool: &PgPool, lists: &[(u32, String)]) -> (Value, Vec<String>) {
    let home = r#"<a href="userdetails.php?id=123"><b>t</b></a> <a href="logout.php">退出</a>"#;
    let paths: Vec<String> = lists
        .iter()
        .map(|(page, _)| match page {
            0 => LIST.to_owned(),
            page => format!("{LIST}&page={page}"),
        })
        .collect();
    let mut pages = vec![("", home), ("userdetails.php?id=123", "<p>资料</p>")];
    pages.extend(
        paths
            .iter()
            .zip(lists)
            .map(|(path, (_, body))| (path.as_str(), body.as_str())),
    );
    let site = json!({"id": 1, "name": "合成站", "url": "https://pt.example.org/",
        "domain": "https://pt.example.org/", "schema": "NexusPhp", "cookie": "a=1"});
    let (data, mut requests) = refresh(pool, site, &pages).await;
    requests.retain(|path| path.starts_with(LIST));
    (data, requests)
}

/// 翻页链接是脚本时按固定接口逐页读取，同一种子只算一次。
#[tokio::test]
async fn scripted_pages_are_followed_and_deduplicated() {
    let (_db, pool) = pool("userdata_nexus_pages").await;
    let clear = r#"document.getElementById("ka1").innerHTML="";"#;
    let quoted = format!(r#"{clear}getusertorrentlistajax(123,"seeding","ka1",1);"#);
    for (first, second, last, expected) in [
        // 首屏与第一页相同，末页仍有重叠
        ("112", "112", "23", 3),
        ("1", "2", "3", 3),
        // 没有编号的记录不合并
        ("-", "-", "--", 4),
    ] {
        let lists = [
            (0, rows(first, &quoted)),
            (1, rows(second, &next(2))),
            (2, rows(last, &next(1))),
        ];
        let (data, requests) = seeding(&pool, &lists).await;
        let want = [
            LIST.to_owned(),
            format!("{LIST}&page=1"),
            format!("{LIST}&page=2"),
        ];
        assert_eq!(requests, want, "{first}");
        assert_eq!(data["seeding"], expected, "{first}");
        assert_eq!(data["seeding_size"], expected * GB, "{first}");
    }
}

/// 账号、类型或页号不符的脚本不当作翻页；页面为空、无效或重复时停止并保留已统计的部分。
#[tokio::test]
async fn scripted_pages_stop_on_anything_unexpected() {
    let (_db, pool) = pool("userdata_nexus_stop").await;
    for action in [
        "getusertorrentlistajax(456,'seeding','ka1',1)",
        "getusertorrentlistajax(123,'leeching','ka1',1)",
        "getusertorrentlistajax(123,'seeding','ka1',0)",
        "getusertorrentlistajax(123,'seeding','ka1',3)",
        "getusertorrentlistajax(123,'seeding','ka1',1);other()",
        "other('torrents.php?type=seeding')",
    ] {
        let (data, requests) = seeding(&pool, &[(0, rows("1", action))]).await;
        assert_eq!(requests, [LIST], "{action}");
        assert_eq!(data["seeding"], 1, "{action}");
    }
    for last in [
        String::new(),
        rows("3", &next(3)).replace("1 GB", "未知"),
        rows("12", &next(3)),
    ] {
        let lists = [
            (0, rows("1", &next(1))),
            (1, rows("2", &next(2))),
            (2, last.clone()),
        ];
        let (data, requests) = seeding(&pool, &lists).await;
        assert_eq!(requests.len(), 3, "{last}");
        assert_eq!(data["seeding"], 2, "{last}");
        assert_eq!(data["seeding_size"], 2 * GB, "{last}");
    }
}

/// 北洋园的账号栏：不把别处的“总上传量”算进来，也不把做种积分当魔力值。
#[tokio::test]
async fn tjupt_account_block() {
    let (_db, pool) = pool("userdata_tjupt").await;
    let home = r#"<table id="info_block"><tr><td>
        <a href="userdetails.php?id=42" class="User_Name"><b><span>合成用户</span></b></a>
        <a href="logout.php">退出</a><a href="/classes.php#1"><span>无名小辈</span></a>
        魔力值 [<a href="mybonus.php">使用</a>]: <a href="bonus.php?show=log">1,234.5</a>
        做种积分: <a href="bonus.php?show=description">9,876.5</a>
        <span>上传量:</span> 3.5 TiB
        <img class="arrowup">2<img class="arrowdown">3</td></tr></table>
        <a href="userdetails.php?id=99">其他用户</a><p>总上传量: 999 PiB</p>"#;
    let detail = r"<table><tr><td>加入日期</td><td>2025-01-02 03:04:05 (<span>1年前</span>)</td></tr>
        <tr><td>等级</td><td><span>无名小辈</span></td></tr></table>";
    let list = r#"<b>2</b>条记录<br><table class="coltable table-left torrentlist">
        <tr><td>类型</td><td>标题</td><td><img class="size" alt="size"></td>
        <td><img class="seeders" alt="seeders"></td><td>下载数</td></tr>
        <tr><td>电影</td><td><a href="details.php?id=11">一</a></td><td>1.0<br>GiB</td><td>7</td><td>0</td></tr>
        <tr><td>剧集</td><td><a href="details.php?id=12">二</a></td><td>2.0<br>GiB</td><td>8</td><td>1</td></tr>
        </table>"#;
    let site = json!({"id": 1, "name": "北洋园", "url": "https://www.tjupt.org/",
        "domain": "https://www.tjupt.org/", "schema": "NexusPhp", "cookie": "a=1",
        "userdata_path": "torrents.php"});
    let (data, _) = refresh(
        &pool,
        site,
        &[
            ("torrents.php", home),
            ("userdetails.php?id=42", detail),
            ("getusertorrentlistajax.php?userid=42&type=seeding", list),
        ],
    )
    .await;
    for (field, want) in [
        ("username", json!("合成用户")),
        ("user_level", json!("无名小辈")),
        ("bonus", json!(1234.5)),
        ("upload", json!(7 * (1_i64 << 40) / 2)),
        ("download", json!(0)),
        ("ratio", json!(0.0)),
        ("seeding", json!(2)),
        ("seeding_size", json!(3 * GB)),
        ("leeching", json!(3)),
        ("join_at", json!("2025-01-02 03:04:05")),
    ] {
        assert_eq!(data[field], want, "{field}");
    }
}

/// 读取用户数据遵守站点的访问间隔；读到一半站点返回 429 时整次放弃，不留下只读到一部分的做种数，随后暂停访问。
#[tokio::test]
async fn site_limits_pace_and_stop_the_visit() {
    let (_db, pool) = pool("userdata_nexus_limits").await;
    let home = r#"<a href="userdetails.php?id=123"><b>t</b></a> <a href="logout.php">退出</a>"#;
    let site = json!({"id": 1, "name": "合成站", "url": "https://pt.example.org/", "limit_seconds": 1,
        "domain": "https://pt.example.org/", "schema": "NexusPhp", "cookie": "a=1"});
    let list = rows("12", "");
    let pages = [
        ("", home),
        ("userdetails.php?id=123", "<p>资料</p>"),
        (LIST, &list),
    ];
    let started = std::time::Instant::now();
    let (data, requests) = refresh(&pool, site.clone(), &pages).await;
    assert_eq!(data["seeding"], 2);
    let least = u64::try_from(requests.len()).unwrap() - 1;
    assert!(started.elapsed().as_secs() >= least, "{requests:?}");

    let http = Arc::new(FakeHttp::default());
    let reply = |status: u16, body: &str| json!([{"status": status, "headers": {}, "body": body}]);
    let base = "https://pt.example.org/";
    *http.routes.lock().unwrap() = Map::from_iter([
        (base.to_owned(), reply(200, home)),
        (format!("{base}userdetails.php?id=123"), reply(429, "")),
    ]);
    let contract = json!({"site_user_agent": null, "user_agent": "MP/1", "proxy": null});
    let access = access(
        pool,
        Arc::clone(&http),
        Arc::<FakeSites>::default(),
        Arc::new(RequestRateLimiter::default()),
        settings(&contract),
    );
    assert!(access.refresh_userdata(&site).await.is_none());
    let sent = http.requests.lock().unwrap().len();
    assert_eq!(sent, 2);
    assert!(access.refresh_userdata(&site).await.is_none());
    assert_eq!(http.requests.lock().unwrap().len(), sent);
}
