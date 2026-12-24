//! 用 `FlareSolverr` 打开页面的契约回放：`contracts/flaresolverr/network.json` 由
//! `scripts/export_flaresolverr_contract.py` 在 Python 版上导出，逐项比较发给 `FlareSolverr` 的请求与结果，以及验证码
//! 下载与 OCR 请求。

mod support;

use std::path::PathBuf;
use std::sync::Arc;

use mp_config::{Environment, ProxyServer, Settings};
use mp_site_access::connection::RenderRequest;
use mp_site_access::flaresolverr::NOT_CONFIGURED;
use mp_site_access::ocr::recognize;
use mp_site_access::{FlareSolverr, SiteBrowser, SiteRequest, SolverSettings};
use serde_json::{Value, json};
use support::{Diff, FakeHttp};

fn contract() -> Value {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/flaresolverr/network.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn text(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

fn queued(replies: &Value) -> Arc<FakeHttp> {
    let http = Arc::new(FakeHttp::default());
    let replies = replies.as_array().unwrap().iter().cloned();
    http.replies.lock().unwrap().extend(replies);
    http
}

fn solver(http: &Arc<FakeHttp>, settings: SolverSettings) -> FlareSolverr {
    FlareSolverr::new(
        Arc::clone(http) as Arc<dyn mp_site_access::SiteHttp>,
        Arc::new(move || settings.clone()),
    )
}

fn request() -> RenderRequest {
    RenderRequest {
        url: "https://pt.example.org/".into(),
        cookie: "a=1".into(),
        ua: "UA/1".into(),
        proxy: false,
        timeout: 20,
    }
}

/// 会话编号每次随机：核对是合法的 UUID v4 且各请求一致后换成占位。
fn mask_sessions(requests: &mut [Value]) {
    let mut seen: Option<String> = None;
    for request in requests {
        let Some(session) = request["body"]["json"].get_mut("session") else {
            continue;
        };
        let id = session.as_str().unwrap().to_owned();
        let parts: Vec<usize> = id.split('-').map(str::len).collect();
        assert_eq!(parts, [8, 4, 4, 4, 12], "{id}");
        assert_eq!(id.as_bytes()[14], b'4', "{id}");
        assert_eq!(seen.get_or_insert_with(|| id.clone()), &id);
        *session = json!("<session>");
    }
}

/// 请求与 Python 相同。`FlareSolverr` 没有给出结果时 Python 改用内置浏览器（`engine` 不为空），这里没有页面。
#[tokio::test]
async fn requests_match_python() {
    let contract = contract();
    let scenarios = contract["scenarios"].as_array().unwrap();
    assert!(scenarios.len() > 15);
    let mut diff = Diff::default();
    for scenario in scenarios {
        let name = scenario["name"].as_str().unwrap();
        let proxy = &scenario["proxy"];
        let http = queued(&scenario["replies"]);
        let settings = SolverSettings {
            url: text(&scenario["solver"]),
            proxy: proxy.is_object().then(|| ProxyServer {
                server: text(&proxy["server"]).unwrap(),
                username: text(&proxy["username"]),
                password: text(&proxy["password"]),
            }),
        };
        let solver = solver(&http, settings);
        let page = solver.render(RenderRequest {
            url: text(&scenario["url"]).unwrap(),
            cookie: text(&scenario["cookies"]).unwrap(),
            ua: text(&scenario["ua"]).unwrap(),
            proxy: proxy.is_object(),
            timeout: scenario["timeout"].as_u64().unwrap(),
        });
        let page = page.await.unwrap();
        let fell_back = !scenario["engine"].is_null();
        let wanted = if fell_back {
            &Value::Null
        } else {
            &scenario["result"]
        };
        diff.eq(&format!("{name} 结果"), wanted, &json!(page));
        let mut requests = http.requests.lock().unwrap().clone();
        mask_sessions(&mut requests);
        let requests = json!(requests);
        diff.eq(&format!("{name} 请求"), &scenario["requests"], &requests);
    }
    diff.finish();
}

/// 没有配置地址时说明原因，一个请求都不发。
#[tokio::test]
async fn missing_address_is_explained() {
    let http = Arc::new(FakeHttp::default());
    let solver = solver(&http, SolverSettings::default());
    let page = solver.render(request()).await;
    assert_eq!(page, Err(NOT_CONFIGURED.to_owned()));
    assert!(http.requests.lock().unwrap().is_empty());
    for part in ["没有配置 FlareSolverr", "「用 FlareSolverr 打开」"] {
        assert!(NOT_CONFIGURED.contains(part));
    }
}

/// 填了地址就用，不看 `BROWSER_EMULATION`；空文本视为没有填。
#[test]
fn only_the_address_decides() {
    let read = |pairs: &[(&str, &str)]| {
        let dir = std::env::temp_dir().join(format!("mp-solver-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir = dir.to_string_lossy().into_owned();
        let pairs = pairs.iter().copied().chain([("CONFIG_DIR", dir.as_str())]);
        let env = Environment::new(pairs);
        SolverSettings::from_settings(&Settings::load_with(env, Vec::new()).unwrap())
    };
    let address = ("FLARESOLVERR_URL", "http://solver.test:8191");
    for emulation in ["cloakbrowser", "flaresolverr", "Playwright", ""] {
        let settings = read(&[address, ("BROWSER_EMULATION", emulation)]);
        assert_eq!(settings.url.as_deref(), Some(address.1), "{emulation}");
        for blank in ["", "  "] {
            let pairs = [
                ("FLARESOLVERR_URL", blank),
                ("BROWSER_EMULATION", emulation),
            ];
            assert_eq!(read(&pairs).url, None, "{emulation}");
        }
    }
    // 代理的账号不进调试输出。
    let settings = read(&[
        address,
        (
            "PROXY_HOST",
            "http://proxy-user:proxy-secret@proxy.test:3128",
        ),
    ]);
    let proxy = settings.proxy.as_ref().unwrap();
    assert_eq!(proxy.password.as_deref(), Some("proxy-secret"));
    let shown = format!("{settings:?}");
    assert!(!shown.contains("proxy-secret") && !shown.contains("proxy-user"));
}

/// 识别请求与 Python 相同，只有图片改成逐跳取（跳到别的主机时不带 Cookie）。
#[tokio::test]
async fn captcha_requests_match_python() {
    let contract = contract();
    let mut diff = Diff::default();
    for scenario in contract["captchas"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        let http = queued(&scenario["replies"]);
        let image = SiteRequest {
            url: "https://pt.example.org/image.php".into(),
            cookie: Some("a=1; ".into()),
            ua: Some("UA/1".into()),
            ..SiteRequest::default()
        };
        let result = recognize(&*http, scenario["host"].as_str().unwrap(), image).await;
        diff.eq(
            &format!("{name} 失败"),
            &scenario["failed"],
            &json!(result.is_err()),
        );
        diff.eq(
            &format!("{name} 结果"),
            &scenario["result"],
            &json!(result.ok()),
        );
        let mut wanted = scenario["requests"].clone();
        wanted[0]["redirects"] = json!(false);
        let requests = json!(*http.requests.lock().unwrap());
        diff.eq(&format!("{name} 请求"), &wanted, &requests);
    }
    diff.finish();
}
