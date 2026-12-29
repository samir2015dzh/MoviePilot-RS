//! 签到的行为：Cookie 只给站点自己的地址，凭据不外露，停用、并发、接口与定时服务。

use std::sync::atomic::Ordering;
use std::time::Duration;

use mp_runtime::event::EventType;
use mp_site_access::flaresolverr::NOT_CONFIGURED;
use serde_json::{Value, json};

use crate::contract::{RENEW, perform, told, urls};
use crate::support::{CONTRACT, LIMIT, Log, SIGN, TOKEN, World, scene};

const DAY: &str = "签到-2026-03-05";

fn plain(name: &str) -> Value {
    scene(&CONTRACT["scenarios"], name)
}

async fn run(world: &World, scene: &Value) -> Value {
    perform(world, scene, &json!({"kind": "run"}), &Value::Null).await
}

fn cookies(result: &Value) -> Vec<(String, bool)> {
    let requests = result["requests"].as_array().unwrap().iter();
    requests
        .map(|request| {
            let url = request["url"].as_str().unwrap().to_owned();
            (url, !request["cookie"].is_null())
        })
        .collect()
}

/// 跳转到别的主机时不带 Cookie，也不把那边的页面当成这个站点的结果；站点自己地址之内的跳转照常。
#[tokio::test(flavor = "multi_thread")]
async fn cookies_stay_on_the_sites_own_host() {
    let world = World::new("cookies").await;
    let scene = plain("命令");
    let page = scene["web"]["GET https://alpha.example/attendance.php"].clone();
    let go = |to: &str| json!({"status": 302, "location": to});
    world.seed(&scene).await;
    let first = "GET https://alpha.example/attendance.php";
    world
        .sites
        .set_web(&json!({first: go("/signed.php"), "GET https://alpha.example/signed.php": page}));
    let stayed = run(&world, &scene).await;
    assert_eq!(told(&stayed), ["【甲站】签到成功"]);
    assert!(cookies(&stayed).iter().all(|(_, sent)| *sent), "{stayed}");

    // 站点地址写的是 http，站点自己升到 https：同一个主机，照常。
    let mut upgraded = scene.clone();
    upgraded["sites"][0]["url"] = json!("http://alpha.example/");
    world.seed(&upgraded).await;
    world
        .sites
        .set_web(&json!({"GET http://alpha.example/attendance.php": go(&first[4..]), first: page}));
    let result = run(&world, &upgraded).await;
    assert_eq!(told(&result), ["【甲站】签到成功"]);
    assert!(cookies(&result).iter().all(|(_, sent)| *sent), "{result}");

    for elsewhere in [
        "https://elsewhere.example/",
        "https://sub.alpha.example/",
        "http://alpha.example/",
    ] {
        world.seed(&scene).await;
        world.sites.set_web(&json!({
            first: go(elsewhere),
            "GET https://alpha.example/": go(elsewhere),
            format!("GET {elsewhere}"): page,
        }));
        let left = run(&world, &scene).await;
        assert!(
            told(&left)[0].contains("网站跳转到了别的地址，没有带上 Cookie"),
            "{left}"
        );
        assert_eq!(
            cookies(&left),
            [
                ("https://alpha.example/attendance.php".to_owned(), true),
                (elsewhere.to_owned(), false),
                ("https://alpha.example/".to_owned(), true),
                (elsewhere.to_owned(), false),
            ]
        );
    }
    world.finish().await;
}

/// 专用签到只发往登记的地址；取页面与提交表单遇到跳转都不把 Cookie 带走，提交不重发。
#[tokio::test(flavor = "multi_thread")]
async fn special_sites_keep_their_cookies_too() {
    let world = World::new("special").await;
    let away = json!({"status": 302, "location": "https://elsewhere.example/x"});
    for (name, moved) in [
        ("彩虹岛：成功", "GET https://ptchdbits.co/bakatest.php"),
        ("彩虹岛：成功", "POST https://ptchdbits.co/bakatest.php"),
        ("听听歌：成功", "POST https://totheglory.im/signed.php"),
        ("天空：成功", "POST https://hdsky.me/image_code_ajax.php"),
        ("天空：成功", "POST https://hdsky.me/showup.php"),
        (
            "U2：成功",
            "POST https://u2.dmhy.org/showup.php?action=show",
        ),
        ("猫站：成功", "GET https://pterclub.net/attendance-ajax.php"),
        (
            "学校：成功",
            "GET https://pt.btschool.club/index.php?action=addbonus",
        ),
    ] {
        let mut scene = plain(name);
        scene["web"][moved] = away.clone();
        scene["web"]["GET https://elsewhere.example/x"] = json!("签到成功");
        if name.starts_with("U2") {
            // 回读一直看不到完成提示。
            let form = scene["web"]["GET https://u2.dmhy.org/showup.php"][0].take();
            scene["web"]["GET https://u2.dmhy.org/showup.php"] = form;
        }
        world.seed(&scene).await;
        let result = run(&world, &scene).await;
        for (url, sent) in cookies(&result) {
            assert_eq!(sent, !url.contains("elsewhere"), "{name} {moved}：{url}");
        }
        let asked = urls(&result).iter().filter(|url| *url == moved).count();
        // 天空取验证码图片最多试四次，不算提交；签到只提交一次。
        let most = if moved.contains("image_code") { 4 } else { 1 };
        assert!(asked <= most, "{name} {moved}：{asked}");
        assert!(
            !told(&result)[0].contains("】签到成功"),
            "{name} {moved}：{result}"
        );
    }
    // 名字相近的地址不走专用签到，Cookie 也不会发到登记的地址去。
    for url in [
        "https://hdsky.me.evil.example/",
        "https://xpterclub.net/",
        "https://dmhy.org/",
    ] {
        let mut scene = plain("命令");
        scene["sites"][0]["url"] = json!(url);
        scene["web"] =
            json!({format!("GET {url}attendance.php"): null, format!("GET {url}"): null});
        world.seed(&scene).await;
        let result = run(&world, &scene).await;
        assert_eq!(
            urls(&result),
            [format!("GET {url}attendance.php"), format!("GET {url}")]
        );
    }
    world.finish().await;
}

/// 站点把 Cookie、密钥写进应答时，不进日志、通知、数据页、历史与接口应答。
#[tokio::test(flavor = "multi_thread")]
async fn credentials_stay_out_of_everything_shown() {
    let log = Log::install();
    let world = World::new("hidden").await;
    let mut scene = plain("接口登录失败");
    let key = "contract-api-key";
    scene["apis"] = json!({"4": [false, format!("密钥 {key} 无效，见 https://delta.example/?passkey=contract-passkey-1")]});
    world.seed(&scene).await;
    let failed = run(&world, &scene).await;
    assert!(told(&failed)[0].contains("密钥 [已隐藏] 无效"), "{failed}");
    let reply = world
        .sign(&json!({"url": "https://delta.example/"}), Some(TOKEN))
        .await;
    assert_eq!((reply.0, &reply.1["success"]), (200, &json!(false)));

    let mut sky = plain("天空：别的原因");
    sky["web"]["POST https://hdsky.me/showup.php"] =
        json!(r#"{"success":false,"message":"contract-secret-10"}"#);
    world.seed(&sky).await;
    let strange = run(&world, &sky).await;
    let page = world.page().await;
    let missing = world
        .sign(
            &json!({"url": "https://none.example/?passkey=contract-passkey-2"}),
            Some(TOKEN),
        )
        .await;
    assert!(missing.1["message"].as_str().unwrap().contains("不存在"));

    let mut shown = json!([failed, reply.1, strange, page, missing.1]);
    for step in [0, 2] {
        // 请求本身当然带着 Cookie。
        shown[step]["requests"] = Value::Null;
    }
    let (shown, log) = (shown.to_string(), log.text());
    assert!(
        log.contains("hdsky.me") || log.contains("天空"),
        "日志里应有签到过程"
    );
    for secret in [key, "contract-passkey", "contract-secret", TOKEN] {
        assert!(!shown.contains(secret), "{secret}：{shown}");
        assert_eq!(
            log.lines().find(|line| line.contains(secret)),
            None,
            "{secret}"
        );
    }
    world.finish().await;
}

/// 停用插件时不再访问新的站点；没有做的不算做过，重新启用后接着做。
#[tokio::test(flavor = "multi_thread")]
async fn stopping_leaves_the_rest_for_next_time() {
    let world = World::new("stopping").await;
    let mut scene = plain("三个站点");
    let good = scene["web"]["GET https://alpha.example/attendance.php"].clone();
    for host in ["beta", "gamma"] {
        scene["web"][format!("GET https://{host}.example/attendance.php")] = good.clone();
    }
    world.seed(&scene).await;
    *world.sites.slow.lock().unwrap() = Duration::from_millis(500);
    world.start().await;
    world
        .until("开始访问", |world| {
            world.sites.active.load(Ordering::SeqCst) == 1
        })
        .await;
    world.runtime.set_enabled(SIGN, false).await.unwrap();
    let limit = std::time::Instant::now() + LIMIT;
    while !world.data(SIGN).await.contains_key(DAY) {
        assert!(std::time::Instant::now() < limit, "没有存下已经完成的站点");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    *world.sites.slow.lock().unwrap() = Duration::ZERO;
    let today = world.data(SIGN).await[DAY].clone();
    assert_eq!((&today["do"], &today["retry"]), (&json!([1]), &json!([])));
    let before = world.sites.take_requests();
    assert_eq!(before.len(), 1);
    world.runtime.set_enabled(SIGN, true).await.unwrap();
    world.until("上一轮收尾", |world| !world.is_running()).await;
    let rest = run(&world, &scene).await;
    let wanted = ["beta", "gamma"].map(|host| format!("GET https://{host}.example/attendance.php"));
    assert_eq!(urls(&rest), wanted);
    assert_eq!(rest["data"][SIGN][DAY]["do"], json!([1, 2, 3]));
    world.finish().await;
}

/// 同时触发的两轮排队执行，后一轮看到前一轮的结果，不重复签到；一轮里同时访问的站点不超过设置的数量。
#[tokio::test(flavor = "multi_thread")]
async fn rounds_wait_for_each_other() {
    let world = World::new("rounds").await;
    let mut scene = plain("各种失败");
    let web: Vec<(String, Value)> = (1..=8)
        .map(|n| {
            (
                format!("GET https://s{n}.example/attendance.php"),
                json!("<a href='logout.php'>x</a><b>签到成功</b>"),
            )
        })
        .collect();
    scene["web"] = Value::Object(web.into_iter().collect());
    scene["config"]["queue_cnt"] = json!("3");
    world.seed(&scene).await;
    *world.sites.slow.lock().unwrap() = Duration::from_millis(100);
    let command = json!({"action": "site_signin", "user": "10001"});
    let event = || world.event(EventType::PluginAction, &command);
    let both = tokio::join!(event(), event());
    assert_eq!(both, (true, true));
    assert_eq!(world.sites.take_requests().len(), 8);
    assert_eq!(world.sites.peak.load(Ordering::SeqCst), 3);
    world.finish().await;
}

/// 接口只签站点表里有的站点，访问的地址以站点表为准；没有密钥进不来。
#[tokio::test(flavor = "multi_thread")]
async fn api_only_signs_known_sites() {
    let world = World::new("api").await;
    let scene = plain("接口");
    world.seed(&scene).await;
    let alpha = json!({"url": "https://alpha.example/any?x=1"});
    let ok = world.sign(&alpha, Some(TOKEN)).await;
    assert_eq!(
        ok,
        (
            200,
            json!({
                "success": true, "message": "站点【甲站】签到成功",
                "data": {"signin_success": true, "login_success": true},
            })
        )
    );
    // 访问的是站点表里的地址，不是参数里的。
    let asked = json!({"requests": world.sites.take_requests()});
    assert_eq!(urls(&asked), ["GET https://alpha.example/attendance.php"]);
    for url in [
        "https://none.example/",
        "http://127.0.0.1:8080/",
        "file:///etc/passwd",
        "alpha.example.evil.example",
        "",
        " ",
    ] {
        let reply = world.sign(&json!({"url": url}), Some(TOKEN)).await;
        assert_eq!(
            (reply.0, &reply.1["success"]),
            (200, &json!(false)),
            "{url}"
        );
    }
    // 没有密钥或密钥不对的进不来。
    for token in [None, Some("wrong")] {
        let reply = world.sign(&alpha, token).await;
        assert!([401, 403].contains(&reply.0), "{reply:?}");
    }
    assert_eq!(world.sites.take_requests(), [json!(null); 0]);
    // 删掉的站点即使还在站点资源里也不签到。
    sqlx::query("DELETE FROM site WHERE id = 1")
        .execute(&world.pool)
        .await
        .unwrap();
    assert_eq!(
        world.sign(&alpha, Some(TOKEN)).await.1["success"],
        json!(false)
    );
    // 插件停用后接口也没有了。
    world.runtime.set_enabled(SIGN, false).await.unwrap();
    assert_ne!(
        world
            .sign(&json!({"url": "beta.example"}), Some(TOKEN))
            .await
            .1["success"],
        json!(true)
    );
    assert_eq!(world.sites.take_requests(), [json!(null); 0]);
    world.finish().await;
}

/// 站点要用 `FlareSolverr` 打开却没有配置（#118）：通用签到与专用签到都说明原因，不改用普通请求。
#[tokio::test(flavor = "multi_thread")]
async fn sites_that_need_flaresolverr_say_so() {
    let world = World::new("solver").await;
    let mut scene = plain("浏览器仿真");
    let missing = json!([{"error": NOT_CONFIGURED}]);
    let web = scene["web"].as_object_mut().unwrap();
    for host in ["a.example", "b.example", "c.example", "pt.btschool.club"] {
        for page in ["", "/", "/attendance.php"] {
            web.insert(format!("RENDER https://{host}{page}"), missing.clone());
        }
    }
    world.seed(&scene).await;
    let result = run(&world, &scene).await;
    let text = &told(&result)[0];
    for site in ["仿真站", "仿真登录", "仿真验证", "学校"] {
        let line = text
            .split('【')
            .find(|line| line.starts_with(&format!("{site}】")));
        let line = line.unwrap_or_else(|| panic!("{text}"));
        assert!(
            line.contains("签到失败") && line.contains(NOT_CONFIGURED),
            "{line}"
        );
    }
    let requests = result["requests"].as_array().unwrap();
    assert!(
        requests.iter().all(|request| request["method"] == "RENDER"),
        "{result}"
    );
    world.finish().await;
}

/// 站点自动更新去掉以后（#118）：Cookie 失效只提示，不发事件，也不登录；它留在库里的配置、数据与安装记录一个字都不变。
#[tokio::test(flavor = "multi_thread")]
async fn an_expired_cookie_is_only_reported() {
    let log = Log::install();
    let world = World::new("expired").await;
    let scene = plain("三个站点");
    world.seed(&scene).await;
    let account = "gamma.example|member-c|contract-pw-c";
    for (statement, value) in [
        (
            "INSERT INTO plugininstance (instance_id, source_plugin_id, is_default_target, is_enabled, config_data, \
             created_at, updated_at) VALUES ('SiteRefresh', 'SiteRefresh', false, true, CAST($1 AS json), \
             '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00')",
            json!({"enabled": true, "notify": true, "siteconf": account}),
        ),
        (
            "INSERT INTO plugindata (plugin_id, key, value) VALUES ('SiteRefresh', 'login_guard', CAST($1 AS json))",
            json!({"3": {"date": "2026-03-04", "fails": 2, "notified": false}}),
        ),
        (
            "UPDATE systemconfig SET value = CAST($1 AS json) WHERE key = 'UserInstalledPlugins'",
            json!([SIGN, "SiteRefresh"]),
        ),
    ] {
        sqlx::query(statement)
            .bind(value.to_string())
            .execute(&world.pool)
            .await
            .unwrap();
    }
    let left = async || -> String {
        sqlx::query_scalar(
            "SELECT concat((SELECT row_to_json(i)::text FROM plugininstance i WHERE instance_id = 'SiteRefresh'), \
             (SELECT row_to_json(d)::text FROM plugindata d WHERE plugin_id = 'SiteRefresh'), \
             (SELECT value::text FROM systemconfig WHERE key = 'UserInstalledPlugins'))",
        )
        .fetch_one(&world.pool)
        .await
        .unwrap()
    };
    let before = left().await;
    for part in [account, "login_guard", "SiteRefresh"] {
        assert!(before.contains(part), "{before}");
    }
    world.runtime.reload(SIGN).await.unwrap();

    let first = run(&world, &scene).await;
    let text = &told(&first)[0];
    assert!(
        text.contains("【丙站】签到失败，状态码：404！；Cookie已失效"),
        "{text}"
    );
    assert!(text.ends_with(RENEW), "{text}");
    let blocks = first["messages"][0]["rich"]["blocks"].as_array().unwrap();
    let footer = blocks.last().unwrap()["text"].as_str().unwrap();
    assert!(footer.ends_with(RENEW), "{footer}");
    assert_eq!(first["events"], json!([]));
    // 接口签单个站点时也写明。
    let reply = world
        .sign(&json!({"url": "https://gamma.example/"}), Some(TOKEN))
        .await;
    assert_eq!(reply.1["success"], false);
    assert!(
        reply.1["message"].as_str().unwrap().ends_with(RENEW),
        "{reply:?}"
    );

    // Cookie 换好以后恢复正常，不再提示。
    world.set_now("2026-03-06T10:00:00");
    let good = scene["web"]["GET https://alpha.example/attendance.php"].clone();
    let mut web = scene["web"].clone();
    web["GET https://gamma.example/attendance.php"] = good;
    world.sites.set_web(&web);
    let next = run(&world, &scene).await;
    assert!(told(&next)[0].contains("【丙站】签到成功"), "{next}");
    assert!(!next.to_string().contains(RENEW), "{next}");
    assert_eq!(next["events"], json!([]));

    // 停用、重新加载签到插件，也不碰它留下的内容。
    world.runtime.set_enabled(SIGN, false).await.unwrap();
    world.runtime.set_enabled(SIGN, true).await.unwrap();
    assert_eq!(left().await, before);
    let shown = json!([
        first["messages"],
        reply.1,
        next["messages"],
        world.page().await
    ]);
    for secret in ["member-c", "contract-pw-c"] {
        assert!(!shown.to_string().contains(secret), "{secret}");
        assert!(!log.text().contains(secret), "{secret}");
    }
    world.finish().await;
}

/// 留空周期每天随机两次，同一天重新加载时沿用；带时段的间隔与写错的周期见 crate 内的用例。
#[tokio::test(flavor = "multi_thread")]
async fn blank_cycle_keeps_the_days_random_times() {
    let world = World::new("random").await;
    let mut scene = plain("命令");
    scene["config"]["cron"] = json!("");
    scene["now"] = json!("2026-03-05T08:00:00");
    world.seed(&scene).await;
    let mut jobs = world.jobs();
    jobs.sort();
    assert_eq!(
        jobs,
        ["AutoSignIn_AutoSignIn_11_00", "AutoSignIn_AutoSignIn_13_00"]
    );
    let saved = world.data(SIGN).await["random_schedule"].clone();
    assert_eq!(
        saved,
        json!({"date": "2026-03-05", "times": [{"hour": 11, "minute": 0}, {"hour": 13, "minute": 0}]})
    );
    world.set_now("2026-03-05T12:00:00");
    world.runtime.reload(SIGN).await.unwrap();
    assert_eq!(world.jobs().len(), 2);
    assert_eq!(world.data(SIGN).await["random_schedule"], saved);
    // 停用后没有定时服务。
    world.runtime.set_enabled(SIGN, false).await.unwrap();
    assert_eq!(world.jobs(), [""; 0]);
    world.finish().await;
}

/// 清理缓存的开关在这一轮开始时就关掉，只重来一次。
#[tokio::test(flavor = "multi_thread")]
async fn clearing_the_day_happens_once() {
    let world = World::new("clean").await;
    let mut scene = plain("清理本日缓存");
    scene["web"]["GET https://alpha.example/attendance.php"] = Value::Null;
    scene["web"]["GET https://alpha.example/"] = Value::Null;
    world.seed(&scene).await;
    let first = run(&world, &scene).await;
    assert_eq!(first["config"][SIGN]["clean"], false);
    assert_eq!(urls(&first).len(), 3);
    let second = run(&world, &scene).await;
    assert_eq!(
        urls(&second),
        [
            "GET https://alpha.example/attendance.php",
            "GET https://alpha.example/"
        ]
    );
    world.finish().await;
}
