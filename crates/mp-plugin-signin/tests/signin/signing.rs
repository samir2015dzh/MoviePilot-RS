//! 签到的行为：Cookie 只给站点自己的地址，凭据不外露，停用、并发、接口与定时服务。

use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use mp_runtime::event::EventType;
use serde_json::{Value, json};

use crate::contract::{perform, told, urls};
use crate::support::{CONTRACT, LIMIT, Log, REFRESH, SIGN, TOKEN, World, scene};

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

/// 账号密码写在配置里，只有超级管理员能读。
#[tokio::test(flavor = "multi_thread")]
async fn only_superusers_read_the_accounts() {
    let world = World::new("readers").await;
    let mut scene = plain("自动更新：登录成功");
    scene["installed"] = json!([REFRESH]);
    world.seed(&scene).await;
    let login = |name: &str, password: &str| {
        let body = format!("username={name}&password={password}");
        let request = Request::post("/api/v1/login/access-token");
        let request = request.header("content-type", "application/x-www-form-urlencoded");
        request.body(Body::from(body)).unwrap()
    };
    let admin = world.send(login("admin", "Passw0rd!")).await;
    let admin = admin.1["access_token"].as_str().unwrap().to_owned();
    let create = json!({"name": "reader", "email": "reader@example.org", "password": "Passw0rd!", "is_active": true, "is_superuser": false});
    let request = Request::post("/api/v1/user/")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {admin}"));
    let created = world
        .send(request.body(Body::from(create.to_string())).unwrap())
        .await;
    assert_eq!(created.1["success"], true, "{created:?}");
    let reader = world.send(login("reader", "Passw0rd!")).await;
    let reader = reader.1["access_token"].as_str().unwrap().to_owned();
    for path in ["SiteRefresh", "form/SiteRefresh"] {
        let ask = async |token: Option<&str>| {
            let mut request = Request::get(format!("/api/v1/plugin/{path}"));
            if let Some(token) = token {
                request = request.header("authorization", format!("Bearer {token}"));
            }
            world.send(request.body(Body::empty()).unwrap()).await
        };
        let (status, body) = ask(Some(&admin)).await;
        assert_eq!(status, 200, "{path}");
        assert!(body.to_string().contains("contract-pw-a"), "{path}：{body}");
        for token in [None, Some(&*reader)] {
            let (status, body) = ask(token).await;
            assert!([400, 401, 403].contains(&status), "{path}：{status}");
            assert!(!body.to_string().contains("contract-pw"), "{path}：{body}");
        }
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
