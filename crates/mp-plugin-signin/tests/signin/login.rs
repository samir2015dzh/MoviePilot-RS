//! 自动登录：什么时候登录、用哪个账号、什么时候停手。每条规则都有登录与不登录两面，规则表见 crate 说明。

use std::sync::atomic::Ordering;
use std::time::Duration;

use mp_runtime::event::EventType;
use serde_json::{Value, json};

use crate::contract::{perform, told, urls};
use crate::support::{CONTRACT, GUARD, Log, REFRESH, SIGN, World, scene};

const PASSWORD: &str = "contract-pw-a";
const SECRET: &str = "JBSWY3DPEHPK3PXP";
const HOME: &str = "GET https://alpha.example/";

/// 甲、乙两个站点，Cookie 都已失效，登录都失败，不发普通通知。
fn failing() -> Value {
    let mut scene = scene(&CONTRACT["scenarios"], "自动更新：登录失败");
    scene["refresh"]["notify"] = json!(false);
    scene
}

/// 原契约里的一个页面样本。
fn sample(name: &str) -> Value {
    let pages = CONTRACT["pages"].as_array().unwrap();
    let page = pages.iter().find(|page| page["name"] == name).unwrap();
    page["html"].clone()
}

impl World {
    /// 触发一次，返回登录了几次。
    async fn attempt(&self, site: i64) -> usize {
        self.refresh(site).await;
        self.sites.take_logins().len()
    }

    /// 一个站点的停手记录：日期、连续失败次数、是否已通知。
    async fn guard(&self, site: i64) -> Value {
        let data = self.data(REFRESH).await;
        data.get(GUARD)
            .map_or(Value::Null, |all| all[site.to_string()].clone())
    }

    fn day(&self, day: u32) {
        self.set_now(&format!("2026-03-{day:02}T10:00:00"));
    }

    fn home(&self, reply: Value) {
        self.sites.set_web(&json!({HOME: reply}));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn one_login_a_day_and_stop_after_three_failures() {
    let world = World::new("stop").await;
    world.seed(&failing()).await;
    assert_eq!(world.attempt(1).await, 1);
    assert_eq!(
        world.guard(1).await,
        json!({"date": "2026-03-05", "fails": 1, "notified": false})
    );
    // 当天再触发几次都不登录，别的站点不受影响。
    assert_eq!(world.attempt(1).await, 0);
    assert_eq!(world.attempt(1).await, 0);
    assert_eq!(world.attempt(2).await, 1);
    // 第二天可以再试一次。
    world.day(6);
    assert_eq!(world.attempt(1).await, 1);
    assert_eq!(told(&json!({"messages": world.take_messages()})), [""; 0]);
    // 第三次失败后停手，关掉了通知也说一次。
    world.day(7);
    assert_eq!(world.attempt(1).await, 1);
    let told = world.take_messages();
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0]["title"], "站点 甲站 已停止自动登录");
    assert_eq!(told[0]["mtype"], "站点");
    // 以后不再登录，也不再通知，连首页都不打开。
    world.sites.take_requests();
    for day in [7, 8, 20] {
        world.day(day);
        assert_eq!(world.attempt(1).await, 0);
    }
    assert_eq!(world.take_messages(), [json!(null); 0]);
    assert_eq!(world.sites.take_requests(), [json!(null); 0]);
    // 重新加载（相当于重启后）仍然停手。
    world.runtime.reload(REFRESH).await.unwrap();
    assert_eq!(world.attempt(1).await, 0);
    assert_eq!(world.attempt(2).await, 1);
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_success_starts_the_count_again() {
    let world = World::new("success").await;
    let mut scene = failing();
    scene["logins"] = json!([false, null, true, false]);
    world.seed(&scene).await;
    for (day, fails) in [(5, 1), (6, 2), (7, 0), (8, 1), (9, 2)] {
        world.day(day);
        assert_eq!(world.attempt(1).await, 1, "{day}");
        assert_eq!(world.guard(1).await["fails"], fails, "{day}");
        // 登录成功的当天也不再登录第二次。
        assert_eq!(world.attempt(1).await, 0, "{day}");
    }
    assert_eq!(world.take_messages(), [json!(null); 0]);
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn changing_the_account_starts_again_for_that_site_only() {
    let world = World::new("account").await;
    let scene = failing();
    world.seed(&scene).await;
    for day in 5..8 {
        world.day(day);
        assert_eq!((world.attempt(1).await, world.attempt(2).await), (1, 1));
    }
    let lines = |a: &str, b: &str| {
        let mut config = scene["refresh"].clone();
        config["siteconf"] = json!(format!("{b}\n{a}"));
        config
    };
    let (a, b) = (
        "alpha.example|member-a|contract-pw-a|JBSWY3DPEHPK3PXP",
        "beta.example|member-b|contract-pw-b",
    );
    // 换次序、改开关都不算改账号。
    world.configure(REFRESH, &lines(a, b)).await;
    assert_eq!((world.attempt(1).await, world.attempt(2).await), (0, 0));
    world
        .configure(REFRESH, &lines(a, "beta.example|member-b|fresh"))
        .await;
    assert_eq!((world.attempt(1).await, world.attempt(2).await), (0, 1));
    assert_eq!(world.guard(1).await["fails"], 3);
    assert_eq!(world.guard(2).await["fails"], 1);
    // 当天刚登录过的站点改了账号，当天可以再试一次。
    world
        .configure(REFRESH, &lines(a, "beta.example|member-b|again"))
        .await;
    assert_eq!((world.attempt(1).await, world.attempt(2).await), (0, 1));
    assert_eq!(world.attempt(2).await, 0);
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_visible_login_form_counts_as_expired() {
    let world = World::new("checks").await;
    let expired = sample("登录页");
    let away = json!({"status": 302, "location": "https://elsewhere.example/login"});
    let cases = [
        ("登录后首页", sample("登录后首页")),
        ("人机验证", sample("人机验证")),
        ("打不开", Value::Null),
        ("空页面", json!("")),
        ("状态码", json!({"status": 502, "text": expired})),
        ("被拒绝", json!({"status": 403, "text": expired})),
        ("看不出来", sample("纯文字")),
        (
            "隐藏的密码框",
            json!("<div style='display:none'><input type='password'></div>"),
        ),
        ("跳转到别的网站", away),
    ];
    for (name, page) in cases {
        world.seed(&failing()).await;
        world
            .sites
            .set_web(&json!({HOME: page, "GET https://elsewhere.example/login": expired}));
        assert_eq!(world.attempt(1).await, 0, "{name}");
        assert_eq!(world.guard(1).await, Value::Null, "{name}");
        // 没有登录就不占当天的次数。
        world.home(expired.clone());
        assert_eq!(world.attempt(1).await, 1, "{name}");
    }
    // 站点自己地址之内的跳转照常判断。
    world.seed(&failing()).await;
    world.sites.set_web(&json!({
        HOME: {"status": 302, "location": "/login.php"},
        "GET https://alpha.example/login.php": expired,
    }));
    assert_eq!(world.attempt(1).await, 1);
    // 首页显示仍然登录着，连续失败清零。
    world.day(6);
    world.home(sample("登录后首页"));
    assert_eq!(world.attempt(1).await, 0);
    assert_eq!(world.guard(1).await["fails"], 0);
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_sites_own_account_is_used() {
    let world = World::new("own").await;
    let account = |line: &str| {
        let mut scene = failing();
        scene["refresh"]["siteconf"] = json!(line);
        scene
    };
    for line in [
        "alpha.example|me|pw",
        "https://www.alpha.example/|me|pw",
        "beta.example|other|pw\nalpha.example|me|pw",
    ] {
        world.seed(&account(line)).await;
        world.refresh(1).await;
        let logins = world.sites.take_logins();
        assert_eq!(
            logins,
            [json!({"site": 1, "username": "me", "password": "pw", "code": ""})],
            "{line}"
        );
    }
    for line in [
        "",
        "beta.example|other|pw",
        "alpha|me|pw",
        "a|me|pw",
        "pha.example|me|pw",
        "alpha.example.evil.example|me|pw",
        "alpha.example|me|p|w",
        "alpha.example|me",
    ] {
        world.seed(&account(line)).await;
        assert_eq!(world.attempt(1).await, 0, "{line}");
        // 没有账号的站点连首页都不用打开。
        assert_eq!(world.sites.take_requests(), [json!(null); 0], "{line}");
    }
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cookie_that_just_changed_is_not_replaced() {
    let world = World::new("changed").await;
    world.seed(&failing()).await;
    *world.sites.slow.lock().unwrap() = Duration::from_millis(300);
    let both = async {
        world
            .until("打开首页", |world| {
                world.sites.active.load(Ordering::SeqCst) == 1
            })
            .await;
        world.set_cookie(1, "uid=1; pass=fresh-cookie-1").await;
    };
    let (count, ()) = tokio::join!(world.attempt(1), both);
    assert_eq!(count, 0);
    assert_eq!(world.guard(1).await, Value::Null);
    *world.sites.slow.lock().unwrap() = Duration::ZERO;
    assert_eq!(world.attempt(1).await, 1);
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn unknown_or_disabled_sites_are_left_alone() {
    let world = World::new("unknown").await;
    let mut scene = failing();
    scene["sites"][1]["is_active"] = json!(false);
    world.seed(&scene).await;
    assert_eq!(
        (
            world.attempt(2).await,
            world.attempt(77).await,
            world.attempt(0).await
        ),
        (0, 0, 0)
    );
    for data in [
        json!({"action": "site_refresh"}),
        json!({"action": "other", "site_id": 1}),
        json!(null),
    ] {
        world.event(EventType::PluginAction, &data).await;
    }
    world.settle().await;
    assert_eq!(world.sites.take_logins(), [json!(null); 0]);
    assert_eq!(world.attempt(1).await, 1);
    // 停用插件后收不到事件。
    world.day(6);
    world.runtime.set_enabled(REFRESH, false).await.unwrap();
    assert_eq!(world.attempt(1).await, 0);
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unfinished_login_is_already_counted() {
    let world = World::new("stuck").await;
    let mut scene = failing();
    scene["logins"] = json!([true]);
    scene["refresh"]["notify"] = json!(true);
    world.seed(&scene).await;
    world.sites.stuck.store(true, Ordering::SeqCst);
    let data = json!({"action": "site_refresh", "site_id": 1});
    let send = || {
        world
            .bus
            .post(EventType::PluginAction, Some(data.clone()), None)
    };
    send();
    world
        .until("开始登录", |world| {
            world.sites.logins.lock().unwrap().len() == 1
        })
        .await;
    // 登录还没有结果：这时停机，也算失败过一次。
    assert_eq!(world.guard(1).await["fails"], 1);
    // 同一个站点不会同时登录两次。
    send();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(world.sites.logins.lock().unwrap().len(), 1);
    // 停用插件不会丢掉已经提交的登录，结果照常记下。
    world.runtime.set_enabled(REFRESH, false).await.unwrap();
    world.sites.stuck.store(false, Ordering::SeqCst);
    let limit = std::time::Instant::now() + crate::support::LIMIT;
    while world.guard(1).await["fails"] != 0 {
        assert!(std::time::Instant::now() < limit, "没有记下登录成功");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    world.finish().await;
}

/// 两个插件一起用：签到发现失效，登录一次；之后签到确认登录，连续失败清零。
#[tokio::test(flavor = "multi_thread")]
async fn signing_in_triggers_one_login_and_clears_the_count() {
    let world = World::new("chain").await;
    let mut scene = scene(&CONTRACT["scenarios"], "三个站点");
    scene["installed"] = json!([SIGN, REFRESH]);
    scene["refresh"] = json!({"enabled": true, "notify": true, "siteconf": "gamma.example|member-c|contract-pw-c"});
    scene["logins"] = json!([false]);
    world.seed(&scene).await;
    let run = json!({"kind": "run"});
    let first = perform(&world, &scene, &run, &Value::Null).await;
    assert_eq!(first["logins"].as_array().unwrap().len(), 1);
    assert_eq!(first["logins"][0]["username"], "member-c");
    let told = told(&first);
    assert!(
        told.contains(&"自动更新Cookie和Ua失败".to_owned()),
        "{told:?}"
    );
    // 当天重试签到，还是失效：不再登录。
    let again = perform(&world, &scene, &run, &Value::Null).await;
    assert!(urls(&again).contains(&"GET https://gamma.example/attendance.php".to_owned()));
    assert_eq!(again["logins"], json!([]));
    assert_eq!(world.guard(3).await["fails"], 1);
    // 所有者更新了 Cookie，签到确认已登录。
    world.day(6);
    let mut web = scene["web"].clone();
    web["GET https://gamma.example/attendance.php"] = sample("登录后首页");
    world.sites.set_web(&web);
    perform(&world, &scene, &run, &Value::Null).await;
    assert_eq!(world.guard(3).await["fails"], 0);
    world.finish().await;
}

/// 没有启用站点自动更新时，签到只提示失效。
#[tokio::test(flavor = "multi_thread")]
async fn without_the_refresher_an_expired_cookie_is_only_reported() {
    let world = World::new("alone").await;
    let mut scene = scene(&CONTRACT["scenarios"], "三个站点");
    scene["installed"] = json!([SIGN, REFRESH]);
    scene["refresh"] = json!({"enabled": false, "notify": true, "siteconf": "gamma.example|member-c|contract-pw-c"});
    world.seed(&scene).await;
    let result = perform(&world, &scene, &json!({"kind": "run"}), &Value::Null).await;
    assert_eq!(result["logins"], json!([]));
    assert!(told(&result)[0].contains("【丙站】签到失败，状态码：404！；Cookie已失效"));
    world.finish().await;
}

/// Cookie 已经换过的站点不触发登录：签到用的是旧 Cookie。
#[tokio::test(flavor = "multi_thread")]
async fn a_stale_result_does_not_trigger_a_login() {
    let world = World::new("stale").await;
    let scene = scene(&CONTRACT["scenarios"], "三个站点");
    world.seed(&scene).await;
    world.set_cookie(3, "uid=3; pass=fresh-cookie-3").await;
    let result = perform(&world, &scene, &json!({"kind": "run"}), &Value::Null).await;
    assert!(told(&result)[0].contains("Cookie已失效"));
    assert_eq!(result["events"], json!([]));
    world.finish().await;
}

/// 用户名、密码、二次验证密钥与 Cookie 不进日志、通知、插件数据。
#[tokio::test(flavor = "multi_thread")]
async fn accounts_stay_out_of_logs_and_notices() {
    let log = Log::install();
    let world = World::new("secrets").await;
    let mut scene = failing();
    scene["refresh"]["notify"] = json!(true);
    scene["logins"] = json!([null, false, true]);
    let good = scene["refresh"]["siteconf"].as_str().unwrap().to_owned();
    // 写错的几行里也有密码，日志只说第几行。
    scene["refresh"]["siteconf"] = json!(format!(
        "typo-secret-1\nx.example|typo-secret-2\nx.example|me|typo-secret-3|typo-secret-4\n{good}"
    ));
    world.seed(&scene).await;
    for day in 5..8 {
        world.day(day);
        assert_eq!(world.attempt(1).await, 1);
    }
    world.day(8);
    world.configure(REFRESH, &json!({"enabled": true, "siteconf": "alpha.example|member-a|contract-pw-a|half-secret"})).await;
    assert_eq!(world.attempt(1).await, 0);
    let shown = json!([world.take_messages(), world.data(REFRESH).await]).to_string();
    let log = log.text();
    for line in [
        "站点配置第 1 行（域名不明）有误",
        "站点配置第 2 行（x.example）有误",
        "站点 甲站 自动登录出错",
        "站点甲站自动更新Cookie和Ua成功",
    ] {
        assert!(log.contains(line), "{line}");
    }
    for secret in [
        PASSWORD,
        SECRET,
        "member-a",
        "contract-pw-b",
        "typo-secret",
        "half-secret",
        "contract-secret",
    ] {
        assert!(!shown.contains(secret), "{secret}：{shown}");
        let line = log.lines().find(|line| line.contains(secret));
        assert_eq!(line, None, "{secret}");
    }
    world.finish().await;
}
