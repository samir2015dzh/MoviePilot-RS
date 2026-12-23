//! 浏览器仿真的网络契约回放：`contracts/browser/network.json` 由 `scripts/export_browser_contract.py` 在 Python 版上
//! 导出，逐项比较 `FlareSolverr` 请求、交给本地浏览器的参数、结果，以及验证码下载与 OCR 请求。

mod support;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use mp_site_access::browser::{BrowserEngine, LoginRequest, captcha_port};
use mp_site_access::connection::RenderRequest;
use mp_site_access::{EmulatedBrowser, EmulationSettings, SiteBrowser, SiteLogin};
use mp_sitebridge::browser::{
    BrowserCredentials, BrowserError, BrowserLogin, BrowserPage, BrowserProxy, CaptchaPort,
    CaptchaRequest,
};
use mp_torrent::transport::BoxFuture;
use serde_json::{Value, json};
use support::{Diff, FakeHttp};

type Outcome<T> = Result<Option<T>, BrowserError>;

/// 本地浏览器替身：记录参数，按预设应答。
#[derive(Default)]
struct FakeEngine {
    pages: Mutex<Vec<Value>>,
    error: Mutex<Option<BrowserError>>,
}

impl FakeEngine {
    fn take<T>(&self, page: &BrowserPage, value: T) -> Outcome<T> {
        self.pages.lock().unwrap().push(json!({
            "headless": page.headless,
            "humanize": page.humanize,
            "human_preset": page.human_preset,
            "ua": page.ua,
            "proxy": page.proxy.as_ref().map(|proxy| proxy.to_json("server")),
            "cookies": page.cookies,
            "timeout": page.timeout,
        }));
        match self.error.lock().unwrap().take() {
            Some(error) => Err(error),
            None => Ok(Some(value)),
        }
    }
}

impl BrowserEngine for FakeEngine {
    fn render(&self, page: BrowserPage) -> BoxFuture<'_, Outcome<String>> {
        Box::pin(async move { self.take(&page, "<html>ok</html>".to_owned()) })
    }

    fn login(
        &self,
        page: BrowserPage,
        _credentials: BrowserCredentials,
        _captcha: CaptchaPort,
    ) -> BoxFuture<'_, Outcome<BrowserLogin>> {
        Box::pin(async move {
            self.take(
                &page,
                BrowserLogin {
                    cookie: Some("c=1; ".into()),
                    ua: Some("UA".into()),
                    message: String::new(),
                },
            )
        })
    }
}

fn contract() -> Value {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/browser/network.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn text(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

struct Rig {
    engine: Arc<FakeEngine>,
    http: Arc<FakeHttp>,
    browser: EmulatedBrowser,
}

fn rig(scenario: &Value) -> Rig {
    let proxy = &scenario["proxy"];
    let settings = EmulationSettings {
        flaresolverr: text(&scenario["emulation"])
            .is_some_and(|name| name.to_lowercase() == "flaresolverr"),
        flaresolverr_url: text(&scenario["solver"]).filter(|url| !url.is_empty()),
        ocr_host: "http://ocr.test:9300".into(),
        proxy: proxy.is_object().then(|| BrowserProxy {
            server: text(&proxy["server"]).unwrap(),
            username: text(&proxy["username"]),
            password: text(&proxy["password"]),
        }),
        humanize: true,
        human_preset: "default".into(),
    };
    let engine = Arc::new(FakeEngine::default());
    let http = Arc::new(FakeHttp::default());
    http.replies.lock().unwrap().extend(
        scenario["replies"]
            .as_array()
            .into_iter()
            .flatten()
            .cloned(),
    );
    let browser = EmulatedBrowser::new(
        Arc::clone(&engine) as Arc<dyn BrowserEngine>,
        Arc::clone(&http) as Arc<dyn mp_site_access::SiteHttp>,
        Arc::new(move || settings.clone()),
    );
    Rig {
        engine,
        http,
        browser,
    }
}

fn render_request(scenario: &Value) -> RenderRequest {
    RenderRequest {
        url: text(&scenario["url"]).unwrap(),
        cookie: text(&scenario["cookies"]).unwrap_or_default(),
        ua: text(&scenario["ua"]).unwrap_or_default(),
        proxy: scenario["proxy"].is_object(),
        timeout: scenario["timeout"].as_u64().unwrap_or(20),
    }
}

fn login_request(scenario: &Value) -> LoginRequest {
    LoginRequest {
        url: text(&scenario["url"]).unwrap(),
        credentials: BrowserCredentials {
            username: "member".into(),
            password: "synthetic-pass".into(),
            two_step_code: None,
        },
        proxy: scenario["proxy"].is_object(),
        timeout: scenario["timeout"].as_u64().unwrap_or(20),
        same_host: false,
    }
}

fn login_json(login: Option<BrowserLogin>) -> Value {
    login.map_or(Value::Null, |login| {
        json!([login.cookie, login.ua, login.message])
    })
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

#[tokio::test]
async fn flaresolverr_and_browser_match_python() {
    let contract = contract();
    let scenarios = contract["scenarios"].as_array().unwrap();
    assert!(scenarios.len() > 40);
    let mut diff = Diff::default();
    for scenario in scenarios {
        let name = scenario["name"].as_str().unwrap();
        let rig = rig(scenario);
        let result = if scenario["operation"] == "render" {
            json!(rig.browser.render(render_request(scenario)).await.unwrap())
        } else {
            login_json(rig.browser.login(login_request(scenario)).await)
        };
        diff.eq(&format!("{name} 结果"), &scenario["result"], &result);
        let engine = rig.engine.pages.lock().unwrap().first().cloned();
        diff.eq(
            &format!("{name} 浏览器"),
            &scenario["engine"],
            &json!(engine),
        );
        let mut requests = rig.http.requests.lock().unwrap().clone();
        mask_sessions(&mut requests);
        diff.eq(
            &format!("{name} 请求"),
            &scenario["requests"],
            &json!(requests),
        );
    }
    diff.finish();
}

#[tokio::test]
async fn captcha_requests_match_python() {
    let contract = contract();
    let mut diff = Diff::default();
    for scenario in contract["captchas"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        let http = Arc::new(FakeHttp::default());
        http.replies
            .lock()
            .unwrap()
            .extend(scenario["replies"].as_array().unwrap().iter().cloned());
        let port = captcha_port(
            Arc::clone(&http) as Arc<dyn mp_site_access::SiteHttp>,
            scenario["host"].as_str().unwrap(),
        );
        let result = port(CaptchaRequest {
            url: "https://pt.example.org/image.php".into(),
            cookie: "a=1; ".into(),
            ua: "UA/1".into(),
        })
        .await;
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
        let requests = json!(*http.requests.lock().unwrap());
        diff.eq(&format!("{name} 请求"), &scenario["requests"], &requests);
    }
    diff.finish();
}

fn plain() -> Value {
    json!({"emulation": "cloakbrowser", "solver": null, "proxy": null, "url": "https://pt.example.org/",
           "cookies": "a=1", "ua": "UA/1", "timeout": 20, "replies": []})
}

#[tokio::test]
async fn browser_failures_become_results() {
    let scenario = plain();
    let rig = rig(&scenario);
    let fail = |error: BrowserError| *rig.engine.error.lock().unwrap() = Some(error);

    fail(BrowserError::Unavailable("未安装 cloakbrowser".into()));
    let error = rig
        .browser
        .render(render_request(&scenario))
        .await
        .unwrap_err();
    assert!(error.contains("未安装 cloakbrowser"), "{error}");
    for error in [
        BrowserError::QueueTimeout,
        BrowserError::Cancelled,
        BrowserError::LaunchTimeout,
        BrowserError::OperationTimeout { in_login: false },
    ] {
        fail(error);
        assert_eq!(
            rig.browser.render(render_request(&scenario)).await,
            Ok(None)
        );
    }

    fail(BrowserError::Unavailable("未安装 cloakbrowser".into()));
    let login = rig.browser.login(login_request(&scenario)).await.unwrap();
    assert_eq!(login.cookie, None);
    assert!(login.message.contains("未安装 cloakbrowser"), "{login:?}");
    fail(BrowserError::OperationTimeout { in_login: true });
    let login = rig.browser.login(login_request(&scenario)).await.unwrap();
    assert_eq!(
        login.message,
        "仿真登录失败：浏览器操作超时或被中断，实际执行结果未知，实例已撤销"
    );
    fail(BrowserError::QueueTimeout);
    assert_eq!(rig.browser.login(login_request(&scenario)).await, None);
}

#[test]
fn login_request_debug_hides_credentials() {
    let text = format!("{:?}", login_request(&plain()));
    assert!(
        !text.contains("synthetic-pass") && !text.contains("member"),
        "{text}"
    );
}
