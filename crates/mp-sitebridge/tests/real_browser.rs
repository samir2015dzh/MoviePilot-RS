//! 真实 `CloakBrowser` 内核验证：经任务池渲染与登录本机回环页面，检验脚本执行、Cookie、代理认证、验证码、时限与
//! 整树清理。默认不运行；安装 `cloakbrowser` 与内核后执行：
//!
//! ```bash
//! MP_SITEBRIDGE_TEST_PYTHON=<装有 cloakbrowser、lxml 的解释器> \
//! CLOAKBROWSER_CACHE_DIR=<内核目录> CLOAKBROWSER_AUTO_UPDATE=false \
//!     cargo test -p mp-sitebridge --test real_browser -- --ignored --test-threads=1
//! ```
//!
//! 只访问本机，账号与 Cookie 均为合成值。有界面用例另需 `DISPLAY`。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mp_sitebridge::browser::{
    BrowserCredentials, BrowserError, BrowserLimits, BrowserPage, BrowserPool, BrowserProxy,
    BrowserSettings, CaptchaPort,
};

static DIRS: AtomicUsize = AtomicUsize::new(0);

const PASSWORD: &str = "S3cret\"pass&汉字";
const LOGIN_PAGE: &str = r#"<html><head><title>登录</title></head><body>
<form method="post" action="/takelogin">
<input type="text" name="username"><input type="password" name="password">
<img alt="captcha" src="/image?h=1"><input type="text" name="imagestring">
<input type="submit" value="登录"></form></body></html>"#;

/// 收到的一个请求。
#[derive(Debug, Clone)]
struct Seen {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

/// 本机站点，同时充当只记录、不转发的 HTTP 代理。
struct Site {
    base: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Site {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let log = Arc::clone(&log);
                std::thread::spawn(move || serve(stream, &log));
            }
        });
        Self { base, seen }
    }

    fn requests(&self, path: &str) -> Vec<Seen> {
        let seen = self.seen.lock().unwrap();
        seen.iter().filter(|r| r.path == path).cloned().collect()
    }
}

fn serve(stream: TcpStream, log: &Mutex<Vec<Seen>>) {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
            break;
        }
        if let Some((key, value)) = line.split_once(':') {
            headers.push((key.trim().to_lowercase(), value.trim().to_owned()));
        }
    }
    let length = headers
        .iter()
        .find(|(key, _)| key == "content-length")
        .and_then(|(_, value)| value.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0; length];
    let _ = reader.read_exact(&mut body);
    let request = Seen {
        method,
        path,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    };
    log.lock().unwrap().push(request.clone());
    let (status, extra, content) = answer(&request);
    let mut stream = reader.into_inner();
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n{content}",
        content.len()
    );
}

fn answer(request: &Seen) -> (&'static str, &'static str, String) {
    let page = |title: &str, body: &str| {
        format!("<html><head><title>{title}</title></head><body>{body}</body></html>")
    };
    match request.path.as_str() {
        "/script" => (
            "200 OK",
            "",
            page(
                "种子",
                "<div id=\"list\"></div><script>document.getElementById('list').textContent = '渲染' + (1 + 1) + navigator.webdriver</script>",
            ),
        ),
        "/challenge" => (
            "200 OK",
            "",
            page(
                "Just a moment...",
                "<script>setTimeout(() => { location.href = '/passed' }, 2500)</script>",
            ),
        ),
        "/gallery" => {
            let port = request.header("host").unwrap().rsplit_once(':').unwrap().1;
            let own = "<img src=\"/own.png\">";
            let other = format!("<img src=\"http://localhost:{port}/other.png\">");
            let script = format!("<script src=\"http://localhost:{port}/other.js\"></script>");
            (
                "200 OK",
                "Set-Cookie: uid=2; Path=/\r\n",
                page("图库", &format!("{own}{other}{script}")),
            )
        }
        "/passed" => ("200 OK", "", page("通过", "真正的页面")),
        "/spin" => (
            "200 OK",
            "",
            page(
                "卡死",
                "<script>window.addEventListener('load', () => setTimeout(() => { while (true) {} }, 0))</script>",
            ),
        ),
        "/login" => ("200 OK", "", LOGIN_PAGE.into()),
        "/takelogin"
            if request.body.contains("username=user&") && request.body.contains("a1b2") =>
        {
            (
                "302 Found",
                "Location: /index\r\nSet-Cookie: uid=1001; HttpOnly; Path=/\r\nSet-Cookie: pass=session-token; HttpOnly; Path=/\r\n",
                String::new(),
            )
        }
        "/takelogin" => (
            "200 OK",
            "",
            page("失败", "<div class=\"error\">用户名或密码不正确</div>"),
        ),
        "/index" => (
            "200 OK",
            "",
            page("首页", "<a href=\"/logout.php\">退出</a>"),
        ),
        _ => ("404 Not Found", "", String::new()),
    }
}

struct Browser {
    root: PathBuf,
    pool: BrowserPool,
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Browser {
    fn new(operation: u64) -> Self {
        let python = std::env::var_os("MP_SITEBRIDGE_TEST_PYTHON")
            .expect("需要 MP_SITEBRIDGE_TEST_PYTHON 指向装有 cloakbrowser 的解释器");
        let root = std::env::temp_dir().join(format!(
            "mpsb-real-{}-{}",
            std::process::id(),
            DIRS.fetch_add(1, Ordering::SeqCst)
        ));
        let settings = BrowserSettings::new(python.into(), root.join("helper"));
        let pool = BrowserPool::new(
            settings,
            Arc::new(move || BrowserLimits {
                max_concurrency: 2,
                queue_timeout: Duration::from_mins(1),
                operation_timeout: Duration::from_secs(operation),
                close_timeout: Duration::from_secs(10),
            }),
        );
        Self { root, pool }
    }
}

fn page(url: String) -> BrowserPage {
    BrowserPage {
        url,
        cookies: None,
        ua: None,
        proxy: None,
        headless: true,
        timeout: 20,
        humanize: false,
        human_preset: "default".into(),
        same_host: false,
    }
}

/// 工作进程及浏览器：环境里带归属标记，或从内核目录启动。
fn owned() -> Vec<(u32, String)> {
    let marker = b"MOVIEPILOT_BROWSER_OWNER=";
    let kernels = std::env::var("CLOAKBROWSER_CACHE_DIR").expect("需要 CLOAKBROWSER_CACHE_DIR");
    std::fs::read_dir("/proc")
        .unwrap()
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .filter_map(|pid| {
            let environ = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
            let command = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
            let command = String::from_utf8_lossy(&command).replace('\0', " ");
            (environ.windows(marker.len()).any(|part| part == marker) || command.contains(&kernels))
                .then_some((pid, command))
        })
        .collect()
}

fn assert_cleaned() {
    let started = Instant::now();
    while !owned().is_empty() && started.elapsed() < Duration::from_secs(3) {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(owned().is_empty(), "仍有浏览器进程：{:?}", owned());
}

fn credentials(username: &str) -> BrowserCredentials {
    BrowserCredentials {
        username: username.into(),
        password: PASSWORD.into(),
        two_step_code: None,
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "需要真实 CloakBrowser 内核"]
async fn renders_scripts_with_cookies_and_user_agent() {
    let (site, browser) = (Site::start(), Browser::new(60));
    let mut request = page(format!("{}/script", site.base));
    request.cookies = Some("uid=1; pass=cookie-token".into());
    request.ua = Some("Mozilla/5.0 (Test) Kernel/1.0".into());
    let html = browser.pool.render(&request).await.unwrap().unwrap();
    assert!(html.contains("渲染2false"), "{html}");
    let seen = &site.requests("/script")[0];
    assert_eq!(seen.header("cookie"), Some("uid=1; pass=cookie-token"));
    assert_eq!(seen.header("user-agent"), request.ua.as_deref());
    assert_cleaned();
}

/// 页面引用的外部主机收不到站点 Cookie；站点自己换发的 Cookie 照常生效。
#[tokio::test(flavor = "multi_thread")]
#[ignore = "需要真实 CloakBrowser 内核"]
async fn keeps_cookies_on_the_site() {
    let (site, browser) = (Site::start(), Browser::new(60));
    let mut request = page(format!("{}/gallery", site.base));
    request.cookies = Some("uid=1; pass=cookie-token".into());
    browser.pool.render(&request).await.unwrap().unwrap();
    let cookie = |path: &str| {
        let seen = site.requests(path);
        assert_eq!(seen.len(), 1, "{path}");
        seen[0].header("cookie").map(str::to_owned)
    };
    assert_eq!(cookie("/gallery").unwrap(), "uid=1; pass=cookie-token");
    let own = cookie("/own.png").unwrap();
    assert!(
        own.contains("uid=2") && own.contains("pass=cookie-token"),
        "{own}"
    );
    assert_eq!(cookie("/other.png"), None);
    assert_eq!(cookie("/other.js"), None);
    assert_cleaned();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "需要真实 CloakBrowser 内核"]
async fn waits_for_the_challenge_page() {
    let (site, browser) = (Site::start(), Browser::new(60));
    let request = page(format!("{}/challenge", site.base));
    let html = browser.pool.render(&request).await.unwrap().unwrap();
    assert!(html.contains("真正的页面"), "{html}");
    assert_cleaned();
}

/// 代理账号随 `CONNECT` 发出（替身代理不转发，因此没有页面）。内核 146.0.7680.177.5 只在 HTTPS 站点的隧道上带代理
/// 账号，明文 HTTP 站点报 `ERR_INVALID_AUTH_CREDENTIALS`；Python 版用同一个库，行为相同。
#[tokio::test(flavor = "multi_thread")]
#[ignore = "需要真实 CloakBrowser 内核"]
async fn authenticates_with_the_proxy_tunnel() {
    let (site, browser) = (Site::start(), Browser::new(60));
    let mut request = page("https://pt.example.org/".into());
    request.proxy = Some(BrowserProxy {
        server: site.base.clone(),
        username: Some("proxy-user".into()),
        password: Some("proxy-pass".into()),
    });
    assert_eq!(browser.pool.render(&request).await, Ok(None));
    let tunnels = site.requests("pt.example.org:443");
    // base64("proxy-user:proxy-pass")
    assert!(
        tunnels.iter().any(|tunnel| tunnel.method == "CONNECT"
            && tunnel.header("proxy-authorization") == Some("Basic cHJveHktdXNlcjpwcm94eS1wYXNz")),
        "{tunnels:?}"
    );
    assert_cleaned();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "需要真实 CloakBrowser 内核"]
async fn logs_in_through_the_form_and_captcha() {
    let (site, browser) = (Site::start(), Browser::new(60));
    let images = Arc::new(Mutex::new(Vec::new()));
    let captcha: CaptchaPort = {
        let images = Arc::clone(&images);
        Arc::new(move |request| {
            images.lock().unwrap().push(request.url);
            Box::pin(async { Ok("a1b2".to_owned()) })
        })
    };
    let mut request = page(format!("{}/login", site.base));
    request.humanize = true;
    let login = browser
        .pool
        .login(&request, &credentials("user"), captcha)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(login.message, "");
    let cookie = login.cookie.unwrap();
    assert!(
        cookie.contains("uid=1001") && cookie.contains("pass=session-token"),
        "{cookie}"
    );
    assert!(login.ua.unwrap().starts_with("Mozilla/5.0"));
    assert_eq!(
        *images.lock().unwrap(),
        [format!("{}/image?h=1", site.base)]
    );
    let posts = site.requests("/takelogin");
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].method, "POST");
    assert_eq!(
        posts[0].body,
        "username=user&password=S3cret%22pass%26%E6%B1%89%E5%AD%97&imagestring=a1b2"
    );
    assert_cleaned();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "需要真实 CloakBrowser 内核"]
async fn rejected_login_reports_the_page_message() {
    let (site, browser) = (Site::start(), Browser::new(60));
    let captcha: CaptchaPort = Arc::new(|_| Box::pin(async { Ok("a1b2".to_owned()) }));
    let login = browser
        .pool
        .login(
            &page(format!("{}/login", site.base)),
            &credentials("other"),
            captcha,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(login.cookie, None);
    assert!(
        login.message.contains("用户名或密码不正确"),
        "{}",
        login.message
    );
    assert!(!login.message.contains("S3cret"), "{}", login.message);
    assert_cleaned();
}

/// 页面脚本死循环时 Playwright 调用不返回，由主进程按操作时限强杀整棵进程树。
#[tokio::test(flavor = "multi_thread")]
#[ignore = "需要真实 CloakBrowser 内核"]
async fn stuck_page_is_killed_at_the_limit() {
    let (site, browser) = (Site::start(), Browser::new(12));
    let result = browser
        .pool
        .render(&page(format!("{}/spin", site.base)))
        .await;
    assert_eq!(
        result,
        Err(BrowserError::OperationTimeout { in_login: false })
    );
    assert_cleaned();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "需要真实 CloakBrowser 内核"]
async fn crash_abandon_and_concurrency_leave_nothing_behind() {
    let (site, browser) = (Site::start(), Browser::new(60));
    let request = page(format!("{}/script", site.base));
    let (first, second, third) = tokio::join!(
        browser.pool.render(&request),
        browser.pool.render(&request),
        browser.pool.render(&request)
    );
    for html in [first, second, third] {
        assert!(html.unwrap().unwrap().contains("渲染2false"));
    }
    assert_cleaned();

    // 调用方中途放弃。
    let challenge = page(format!("{}/challenge", site.base));
    let abandoned =
        tokio::time::timeout(Duration::from_secs(4), browser.pool.render(&challenge)).await;
    assert!(abandoned.is_err());
    let started = Instant::now();
    while browser.pool.active() > 0 && started.elapsed() < Duration::from_secs(10) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_cleaned();

    // 浏览器主进程中途被杀：任务以空结果或错误结束，名额照常归还。
    let pool = browser.pool.clone();
    let task = tokio::spawn(async move { pool.render(&challenge).await });
    let started = Instant::now();
    loop {
        let chrome = owned()
            .into_iter()
            .find(|(_, command)| command.contains("/chrome ") && !command.contains("--type="));
        if let Some((pid, _)) = chrome {
            let killed = std::process::Command::new("kill")
                .args(["-9", &pid.to_string()])
                .status()
                .unwrap();
            assert!(killed.success());
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(15), "浏览器未启动");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!matches!(task.await.unwrap(), Ok(Some(_))));
    assert_cleaned();
    assert!(browser.pool.render(&request).await.unwrap().is_some());
    browser.pool.shutdown().await;
    assert_cleaned();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "需要真实 CloakBrowser 内核与 DISPLAY"]
async fn renders_with_a_visible_window() {
    assert!(
        std::env::var_os("DISPLAY").is_some(),
        "有界面用例需要 DISPLAY"
    );
    let (site, browser) = (Site::start(), Browser::new(60));
    let mut request = page(format!("{}/script", site.base));
    request.headless = false;
    let html = browser.pool.render(&request).await.unwrap().unwrap();
    assert!(html.contains("渲染2false"), "{html}");
    assert_cleaned();
}
