//! 浏览器任务池：替身 `cloakbrowser`（`tests/fixtures/browser`）拉起一棵不会自行退出的假进程树，检验结果、时限、
//! 排队与各种结束方式下的整树清理。不依赖真浏览器，不访问网络。

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};

use mp_sitebridge::browser::{
    BrowserCredentials, BrowserError, BrowserLimits, BrowserLogin, BrowserPage, BrowserPool,
    BrowserProxy, BrowserSettings, CaptchaPort,
};
use serde_json::{Value, json};
use tracing_subscriber::layer::{Context, SubscriberExt};

static DIRS: AtomicUsize = AtomicUsize::new(0);

const PASSWORD: &str = "S3cret\"pass";

fn python() -> PathBuf {
    std::env::var_os("MP_SITEBRIDGE_TEST_PYTHON").map_or_else(|| "python3".into(), PathBuf::from)
}

/// 登录流程需要 lxml；本机测试解释器没有时跳过并注明，CI 上必须有。
fn have_lxml() -> bool {
    let found = std::process::Command::new(python())
        .args(["-I", "-c", "import lxml.etree"])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !found {
        assert!(
            std::env::var_os("GITHUB_ACTIONS").is_none(),
            "CI 的测试解释器缺少 lxml"
        );
        eprintln!("跳过：测试解释器没有 lxml");
    }
    found
}

struct Fixture {
    root: PathBuf,
    pool: BrowserPool,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn limits() -> BrowserLimits {
    BrowserLimits {
        max_concurrency: 3,
        queue_timeout: Duration::from_secs(20),
        operation_timeout: Duration::from_secs(20),
        close_timeout: Duration::from_secs(5),
    }
}

impl Fixture {
    fn new(limits: BrowserLimits) -> Self {
        capture_logs();
        let root = std::env::temp_dir().join(format!(
            "mpsb-browser-{}-{}",
            std::process::id(),
            DIRS.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut settings = BrowserSettings::new(python(), root.join("helper"));
        settings.python_path =
            vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/browser")];
        let pool = BrowserPool::new(settings, Arc::new(move || limits.clone()));
        Self { root, pool }
    }

    /// 一次任务：`mode` 决定替身浏览器的行为，`name` 是它写记录的目录。
    fn page(&self, name: &str, mode: &str) -> BrowserPage {
        let directory = self.root.join(name);
        std::fs::create_dir_all(&directory).unwrap();
        BrowserPage {
            url: "https://pt.example.org/index.php".into(),
            cookies: None,
            ua: (!mode.is_empty()).then(|| mode.to_owned()),
            proxy: None,
            headless: true,
            timeout: 30,
            humanize: true,
            human_preset: directory.display().to_string(),
            same_host: false,
        }
    }

    fn pids(&self, name: &str) -> Vec<u32> {
        std::fs::read_dir(self.root.join(name))
            .unwrap()
            .filter_map(|entry| {
                let name = entry.unwrap().file_name().into_string().unwrap();
                name.strip_prefix("pid-")?.parse().ok()
            })
            .collect()
    }

    fn calls(&self, name: &str) -> Vec<Value> {
        std::fs::read_to_string(self.root.join(name).join("calls.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// 假进程树的三层进程都启动过，并且现在都已退出。
    fn assert_cleaned(&self, name: &str) {
        let pids = self.pids(name);
        assert_eq!(pids.len(), 3, "{name}：{pids:?}");
        let alive: Vec<&u32> = pids.iter().filter(|pid| alive(**pid)).collect();
        assert!(alive.is_empty(), "{name} 仍有存活进程 {alive:?}");
    }

    async fn wait_started(&self, name: &str) {
        let started = Instant::now();
        while self.pids(name).len() < 3 {
            assert!(started.elapsed() < Duration::from_secs(15), "{name} 未启动");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// 进程存活（僵尸视为已退出）。
fn alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        !stat
            .rsplit(')')
            .next()
            .unwrap_or_default()
            .trim_start()
            .starts_with(['Z', 'X'])
    })
}

fn credentials() -> BrowserCredentials {
    BrowserCredentials {
        username: "user".into(),
        password: PASSWORD.into(),
        two_step_code: None,
    }
}

fn no_captcha() -> CaptchaPort {
    Arc::new(|_| Box::pin(async { Ok(String::new()) }))
}

/// 全部测试共用的日志。只给单个线程装订阅者时，别的测试先触发同一处日志会让 `tracing` 把它记为无人关心。
static LOGS: Mutex<String> = Mutex::new(String::new());

struct Logs;

fn capture_logs() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        tracing::subscriber::set_global_default(tracing_subscriber::registry().with(Logs)).unwrap();
    });
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Logs {
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
        struct Visitor<'a>(&'a mut String);
        impl tracing::field::Visit for Visitor<'_> {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                let _ = write!(self.0, "{field}={value:?} ");
            }
        }
        let mut text = LOGS.lock().unwrap();
        event.record(&mut Visitor(&mut text));
        text.push('\n');
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn render_passes_arguments_and_cleans_up() {
    let fixture = Fixture::new(limits());
    let mut page = fixture.page("render", "challenge");
    page.cookies = Some("uid=1".into());
    page.headless = false;
    page.proxy = Some(BrowserProxy {
        server: "http://proxy.test:3128".into(),
        username: Some("proxy-user".into()),
        password: Some("proxy-pass".into()),
    });
    let source = fixture.pool.render(&page).await.unwrap().unwrap();
    assert!(source.contains("logout.php"), "{source}");
    fixture.assert_cleaned("render");
    assert_eq!(fixture.pool.active(), 0);
    assert_eq!(
        fixture.calls("render"),
        vec![
            json!(["launch", {
                "headless": false,
                "proxy": {"server": "http://proxy.test:3128", "username": "proxy-user", "password": "proxy-pass"},
                "user_agent": "challenge",
                "humanize": true,
            }]),
            json!(["context", "add_cookies", [{"name": "uid", "value": "1", "url": "https://pt.example.org/"}]]),
            json!(["page", "goto", "https://pt.example.org/index.php", {"wait_until": "load", "timeout": 30000}]),
            json!(["page", "close"]),
            json!(["context", "close"]),
        ]
    );
}

/// 操作失败、启动失败都只写日志并返回空结果。
#[tokio::test(flavor = "multi_thread")]
async fn failures_return_nothing_and_clean_up() {
    let fixture = Fixture::new(limits());
    let (goto, launch) = (
        fixture.page("goto", "goto-fail"),
        fixture.page("launch", "launch-fail"),
    );
    let (goto, launch) = tokio::join!(fixture.pool.render(&goto), fixture.pool.render(&launch));
    assert_eq!(goto, Ok(None));
    assert_eq!(launch, Ok(None));
    fixture.assert_cleaned("goto");
    fixture.assert_cleaned("launch");
}

/// 启动、操作、关闭各自的时限；关闭超时不影响已取得的结果。
#[tokio::test(flavor = "multi_thread")]
async fn timeouts_kill_the_whole_tree() {
    let fixture = Fixture::new(BrowserLimits {
        operation_timeout: Duration::from_secs(4),
        close_timeout: Duration::from_secs(1),
        ..limits()
    });
    let pages = [
        fixture.page("launch", "launch-hang"),
        fixture.page("goto", "goto-hang"),
        fixture.page("close", "close-hang"),
    ];
    let (launch, goto, close) = tokio::join!(
        fixture.pool.render(&pages[0]),
        fixture.pool.render(&pages[1]),
        fixture.pool.render(&pages[2]),
    );
    assert_eq!(launch, Err(BrowserError::LaunchTimeout));
    assert_eq!(
        goto,
        Err(BrowserError::OperationTimeout { in_login: false })
    );
    assert!(close.unwrap().unwrap().contains("logout.php"));
    for name in ["launch", "goto", "close"] {
        fixture.assert_cleaned(name);
    }
    assert_eq!(fixture.pool.active(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn worker_crash_and_failed_close_clean_up() {
    let fixture = Fixture::new(limits());
    let (crash, close) = (
        fixture.page("crash", "crash"),
        fixture.page("close", "close-fail"),
    );
    let (crash, close) = tokio::join!(fixture.pool.render(&crash), fixture.pool.render(&close));
    assert!(matches!(crash, Err(BrowserError::Crashed(_))), "{crash:?}");
    assert!(close.unwrap().is_some());
    fixture.assert_cleaned("crash");
    fixture.assert_cleaned("close");
}

/// 名额先来先得，排队超时不影响持有者；调用方放弃时整棵清理并归还名额。
#[tokio::test(flavor = "multi_thread")]
async fn queue_is_fair_and_abandoned_calls_release_the_slot() {
    let fixture = Fixture::new(BrowserLimits {
        max_concurrency: 1,
        queue_timeout: Duration::from_secs(1),
        ..limits()
    });
    let holder = {
        let (pool, page) = (fixture.pool.clone(), fixture.page("holder", "goto-hang"));
        tokio::spawn(async move { pool.render(&page).await })
    };
    fixture.wait_started("holder").await;
    let waiting = fixture.page("waiting", "");
    assert_eq!(
        fixture.pool.render(&waiting).await,
        Err(BrowserError::QueueTimeout)
    );
    assert!(fixture.pids("waiting").is_empty());
    assert_eq!(fixture.pool.active(), 1);

    let started = Instant::now();
    holder.abort();
    while fixture.pool.active() > 0 {
        assert!(started.elapsed() < Duration::from_secs(10), "名额没有归还");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    fixture.assert_cleaned("holder");
    assert!(fixture.pool.render(&waiting).await.unwrap().is_some());
    fixture.assert_cleaned("waiting");
}

#[tokio::test(flavor = "multi_thread")]
async fn waiters_run_in_arrival_order_within_the_limit() {
    let fixture = Fixture::new(BrowserLimits {
        max_concurrency: 1,
        ..limits()
    });
    let order = Arc::new(Mutex::new(Vec::new()));
    let mut tasks = Vec::new();
    for index in 0..4 {
        let (pool, page) = (
            fixture.pool.clone(),
            fixture.page(&format!("job-{index}"), ""),
        );
        let order = Arc::clone(&order);
        tasks.push(tokio::spawn(async move {
            let source = pool.render(&page).await.unwrap();
            assert!(pool.active() <= 1);
            order.lock().unwrap().push(index);
            source
        }));
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    for task in tasks {
        assert!(task.await.unwrap().is_some());
    }
    assert_eq!(*order.lock().unwrap(), vec![0, 1, 2, 3]);
}

/// 停止时中断运行中与排队的任务，等全部浏览器进程退出后才返回；之后拒绝新任务。
#[tokio::test(flavor = "multi_thread")]
async fn shutdown_interrupts_and_cleans_everything() {
    let fixture = Fixture::new(BrowserLimits {
        max_concurrency: 1,
        ..limits()
    });
    let spawn = |name: &str, mode: &str| {
        let (pool, page) = (fixture.pool.clone(), fixture.page(name, mode));
        tokio::spawn(async move { pool.render(&page).await })
    };
    let running = spawn("running", "goto-hang");
    fixture.wait_started("running").await;
    let queued = spawn("queued", "");
    tokio::time::sleep(Duration::from_millis(100)).await;
    tokio::time::timeout(Duration::from_secs(10), fixture.pool.shutdown())
        .await
        .unwrap();
    fixture.assert_cleaned("running");
    assert_eq!(running.await.unwrap(), Err(BrowserError::Cancelled));
    assert_eq!(queued.await.unwrap(), Err(BrowserError::Cancelled));
    assert!(fixture.pids("queued").is_empty());
    let late = fixture.page("late", "");
    assert_eq!(
        fixture.pool.render(&late).await,
        Err(BrowserError::Cancelled)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_packages_and_interpreter_are_reported() {
    let fixture = Fixture::new(limits());
    let limits: mp_sitebridge::browser::LimitsSource = Arc::new(limits);
    let plain = BrowserPool::new(
        BrowserSettings::new(python(), fixture.root.join("helper")),
        Arc::clone(&limits),
    );
    let page = fixture.page("none", "");
    let error = plain.render(&page).await.unwrap_err();
    assert!(
        matches!(&error, BrowserError::Unavailable(reason) if reason.contains("未安装 cloakbrowser")),
        "{error:?}"
    );
    let missing = BrowserPool::new(
        BrowserSettings::new("/nonexistent/python".into(), fixture.root.join("helper")),
        limits,
    );
    let error = missing.render(&page).await.unwrap_err();
    assert!(matches!(error, BrowserError::Unavailable(_)), "{error:?}");
    assert_eq!(missing.active(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn login_uses_the_captcha_callback() {
    if !have_lxml() {
        return;
    }
    let fixture = Fixture::new(limits());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let captcha: CaptchaPort = {
        let seen = Arc::clone(&seen);
        Arc::new(move |request| {
            seen.lock()
                .unwrap()
                .push((request.url, request.cookie, request.ua));
            Box::pin(async { Ok("a1b2".to_owned()) })
        })
    };
    let page = fixture.page("login", "login-captcha");
    let login = fixture
        .pool
        .login(&page, &credentials(), captcha)
        .await
        .unwrap();
    assert_eq!(
        login,
        Some(BrowserLogin {
            cookie: Some("uid=1001; pass=session-token; ".into()),
            ua: Some("Fake-Browser/1.0".into()),
            message: String::new(),
        })
    );
    assert_eq!(
        *seen.lock().unwrap(),
        vec![(
            "https://pt.example.org/image.php?h=1".to_owned(),
            "uid=1001; pass=session-token; ".to_owned(),
            "Fake-Browser/1.0".to_owned(),
        )]
    );
    let fills: Vec<Value> = fixture
        .calls("login")
        .into_iter()
        .filter(|call| call[1] == "fill")
        .map(|call| call[3].clone())
        .collect();
    assert_eq!(fills, vec![json!("user"), json!(PASSWORD), json!("a1b2")]);
    fixture.assert_cleaned("login");
}

/// 登录页跳到别的主机时，自动登录（`same_host`）不填写账号；手动更新 Cookie 照旧。
#[tokio::test(flavor = "multi_thread")]
async fn accounts_are_not_typed_on_another_host() {
    if !have_lxml() {
        return;
    }
    let fixture = Fixture::new(limits());
    for (name, mode, same_host, typed) in [
        ("away", "login-away", true, 0),
        ("home", "login", true, 2),
        ("manual", "login-away", false, 2),
    ] {
        let mut page = fixture.page(name, mode);
        page.same_host = same_host;
        let account = credentials();
        let login = fixture.pool.login(&page, &account, no_captcha()).await;
        let login = login.unwrap().unwrap();
        assert_eq!(
            login.cookie.is_some(),
            typed > 0,
            "{name}：{}",
            login.message
        );
        let calls = fixture.calls(name);
        let fills = calls.iter().filter(|call| call[1] == "fill").count();
        assert_eq!(fills, typed, "{name}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn login_timeout_is_distinguished() {
    if !have_lxml() {
        return;
    }
    let fixture = Fixture::new(BrowserLimits {
        operation_timeout: Duration::from_secs(4),
        ..limits()
    });
    let page = fixture.page("login", "login-hang");
    assert_eq!(
        fixture
            .pool
            .login(&page, &credentials(), no_captcha())
            .await,
        Err(BrowserError::OperationTimeout { in_login: true })
    );
    fixture.assert_cleaned("login");
}

/// 浏览器驱动的异常与标准错误会带出填写的内容：日志与返回文案都不能出现密码、Cookie 与代理密码。
#[tokio::test(flavor = "multi_thread")]
async fn credentials_stay_out_of_logs_and_messages() {
    if !have_lxml() {
        return;
    }
    let fixture = Fixture::new(limits());
    let mut goto = fixture.page("goto", "goto-fail");
    goto.cookies = Some("uid=1; pass=cookie-token".into());
    goto.proxy = Some(BrowserProxy {
        server: "http://proxy.test:3128".into(),
        username: Some("proxy-user".into()),
        password: Some("proxy-pass".into()),
    });
    assert_eq!(fixture.pool.render(&goto).await, Ok(None));
    let page = fixture.page("login", "login-leak");
    let login = fixture
        .pool
        .login(&page, &credentials(), no_captcha())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(login.cookie, None);
    let message = login.message;
    assert!(message.starts_with("仿真登录失败：Page.fill"), "{message}");
    assert!(message.contains("fill(\"***\")"), "{message}");
    // 其他测试也写同一份日志，凭据同样不能出现。
    let logs = LOGS.lock().unwrap().clone();
    assert!(
        logs.contains("获取网页源码失败: net::ERR_CONNECTION_REFUSED ***"),
        "{logs}"
    );
    assert!(logs.contains("driver: fill ***"), "{logs}");
    assert!(logs.contains("仿真登录失败"), "{logs}");
    for secret in [
        "S3cret",
        "cookie-token",
        "proxy-pass",
        "session-token",
        "a1b2",
    ] {
        assert!(!logs.contains(secret), "日志出现 {secret}：{logs}");
        assert!(!message.contains(secret), "{message}");
    }
}
