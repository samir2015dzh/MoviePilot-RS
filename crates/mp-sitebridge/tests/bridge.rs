//! 用合成扩展（`tests/fixtures/fake_sites.py`）驱动真实辅助进程：9 个接口、替身回调、
//! 心跳、崩溃重启、自检失败与停止。真资源包不进仓库，见 `docs/sitebridge-calls.md`。
//!
//! 需要 `python3`（3.11 以上；可用 `MP_SITEBRIDGE_TEST_PYTHON` 指定）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mp_sitebridge::browser::{
    BrowserError, BrowserLimits, BrowserPage, BrowserPool, BrowserSettings,
};
use mp_sitebridge::{
    BoxFuture, BridgeError, BridgeState, HelperLogLevel, HostError, HostServices, HttpRequest,
    HttpResponse, SiteBridge, SiteBridgeSettings, SiteOperReply, send_with_mp_http,
};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

static DIRS: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "mpsb-{}-{}",
            std::process::id(),
            DIRS.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("临时目录");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn python() -> PathBuf {
    std::env::var_os("MP_SITEBRIDGE_TEST_PYTHON").map_or_else(|| "python3".into(), PathBuf::from)
}

#[derive(Default)]
struct FakeHost {
    config: Mutex<HashMap<String, Value>>,
    sites: Vec<Map<String, Value>>,
    config_reads: Mutex<Vec<String>>,
    site_calls: Mutex<Vec<(String, Vec<Value>)>>,
    requests: Mutex<Vec<HttpRequest>>,
    logs: Mutex<Vec<(HelperLogLevel, String)>>,
    /// 不联网：HTTP 回调一律回固定的拒绝响应（真资源包验证用）
    offline_http: bool,
}

impl HostServices for FakeHost {
    fn config(&self, name: &str) -> Option<Value> {
        self.config_reads.lock().unwrap().push(name.to_owned());
        self.config.lock().unwrap().get(name).cloned()
    }

    fn site_oper<'a>(
        &'a self,
        method: &'a str,
        args: &'a [Value],
        _kwargs: &'a Map<String, Value>,
    ) -> BoxFuture<'a, Result<SiteOperReply, HostError>> {
        Box::pin(async move {
            self.site_calls
                .lock()
                .unwrap()
                .push((method.to_owned(), args.to_vec()));
            match method {
                "list_active" => Ok(SiteOperReply::Sites(self.sites.clone())),
                "get_by_domain" => Ok(SiteOperReply::Site(
                    self.sites
                        .iter()
                        .find(|row| row.get("domain") == args.first())
                        .cloned(),
                )),
                _ => Err(HostError::unsupported(method)),
            }
        })
    }

    fn http(&self, request: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, HostError>> {
        Box::pin(async move {
            self.requests.lock().unwrap().push(request.clone());
            if self.offline_http {
                return Ok(HttpResponse {
                    status: 200,
                    reason: "OK".into(),
                    url: request.url,
                    headers: vec![("Content-Type".into(), "application/json".into())],
                    body: br#"{"success": false, "message": "offline"}"#.to_vec(),
                    elapsed: Duration::from_millis(1),
                });
            }
            send_with_mp_http(request).await
        })
    }

    fn log(&self, level: HelperLogLevel, message: &str) {
        self.logs.lock().unwrap().push((level, message.to_owned()));
    }
}

fn row(id: i64, domain: &str, seconds: i64, cookie: Option<&str>) -> Map<String, Value> {
    let Value::Object(map) = json!({
        "id": id, "name": domain, "domain": domain, "url": format!("https://{domain}/"),
        "cookie": cookie, "is_active": true,
        "limit_interval": if seconds > 0 { 60 } else { 0 }, "limit_count": 1, "limit_seconds": seconds,
    }) else {
        unreachable!()
    };
    map
}

/// 极简 HTTP/1.1 服务：记录原始请求，按请求体里 uid 是否为 42 返回认证结果。
async fn auth_server() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let record = Arc::clone(&record);
            tokio::spawn(async move {
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = stream.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buffer.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buffer).to_string();
                    if let Some(head_end) = text.find("\r\n\r\n") {
                        let length = text[..head_end]
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())?
                            })
                            .unwrap_or(0);
                        if buffer.len() >= head_end + 4 + length {
                            break;
                        }
                    }
                }
                let text = String::from_utf8_lossy(&buffer).to_string();
                let ok = text.contains("uid=42");
                record.lock().unwrap().push(text);
                let body = if ok {
                    r#"{"ok": true, "message": "Alpha"}"#
                } else {
                    r#"{"ok": false, "message": "拒绝"}"#
                };
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nSet-Cookie: sid=abc; Path=/\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            });
        }
    });
    (format!("http://{address}/auth"), seen)
}

struct Fixture {
    root: TempDir,
    bridge: SiteBridge,
    host: Arc<FakeHost>,
    seen: Arc<Mutex<Vec<String>>>,
}

async fn start(with_extension: bool, tune: impl FnOnce(&mut SiteBridgeSettings)) -> Fixture {
    let root = TempDir::new();
    let resources = root.0.join("resources");
    std::fs::create_dir_all(&resources).unwrap();
    if with_extension {
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_sites.py"),
            resources.join("sites.py"),
        )
        .unwrap();
    }
    let (auth_url, seen) = auth_server().await;
    let host = Arc::new(FakeHost {
        sites: vec![
            row(1, "alpha.test", 0, Some("pass=1; uid=7")),
            row(2, "slow.test", 5, None),
        ],
        ..FakeHost::default()
    });
    {
        let mut config = host.config.lock().unwrap();
        config.insert("VERSION_FLAG".into(), json!("v3"));
        config.insert("RESOURCE_VERSION_FLAG".into(), json!("v3"));
        config.insert("SITE_USER_AGENT".into(), json!(""));
        config.insert("USER_AGENT".into(), json!("MoviePilot/test"));
        config.insert("FAKE_AUTH_URL".into(), json!(auth_url));
    }
    let mut settings = SiteBridgeSettings::new(python(), root.0.join("helper"), resources.clone());
    settings.socket_dir.clone_from(&root.0);
    settings.allow_source_extension = true;
    settings.start_timeout = Duration::from_secs(20);
    settings.call_timeout = Duration::from_secs(5);
    settings.restart_backoff = (Duration::from_millis(100), Duration::from_millis(400));
    tune(&mut settings);
    let bridge = SiteBridge::start(settings, Arc::clone(&host) as Arc<dyn HostServices>);
    Fixture {
        root,
        bridge,
        host,
        seen,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)]
async fn interfaces_and_callbacks() {
    let fx = start(true, |_| {}).await;
    let check = fx.bridge.wait_ready(Duration::from_secs(30)).await.unwrap();
    assert_eq!(check.auth_version.as_deref(), Some("9.9.1"));
    assert_eq!(check.indexer_version.as_deref(), Some("v3-v3"));
    assert_eq!(check.indexer_count, 0);
    assert!(check.pid.is_some());
    assert_eq!(check.extension, "sites.py");

    // 构造时读取的配置与站点：探测下划线属性不回调；list_active 一次
    let reads = fx.host.config_reads.lock().unwrap().clone();
    assert_eq!(reads[..2], ["VERSION_FLAG", "RESOURCE_VERSION_FLAG"]);
    assert!(!reads.iter().any(|name| name.starts_with('_')));
    assert_eq!(fx.host.site_calls.lock().unwrap()[0].0, "list_active");

    assert_eq!(
        fx.bridge.auth_version().await.unwrap().as_deref(),
        Some("9.9.1")
    );
    assert_eq!(
        fx.bridge.indexer_version().await.unwrap().as_deref(),
        Some("v3-v3")
    );
    assert_eq!(fx.bridge.auth_level().await.unwrap(), 1);
    assert!(fx.bridge.get_indexers().await.unwrap().is_empty());
    assert_eq!(
        fx.bridge.get_indexer("alpha.test").await.unwrap(),
        Some(json!({}))
    );
    let sites = fx.bridge.get_indexsites().await.unwrap();
    // StringUtils.get_url_domain：www 前缀去掉，u2.dmhy.org 保留完整主机名
    assert_eq!(
        sites.as_object().unwrap().keys().collect::<Vec<_>>(),
        ["alpha.test", "u2.dmhy.org"]
    );
    assert_eq!(
        fx.bridge.get_authsites().await.unwrap()["alpha"]["name"],
        json!("Alpha")
    );
    assert_eq!(
        fx.bridge.check("slow.test").await.unwrap(),
        (false, String::new())
    );
    let (limited, reason) = fx.bridge.check("slow.test").await.unwrap();
    assert!(limited);
    assert!(reason.contains("5 秒"));

    // 未配置 AUTH_SITE：替身抛 AttributeError，扩展吞成失败
    let (ok, message) = fx.bridge.check_user(None, None).await.unwrap();
    assert!(!ok);
    assert_eq!(message, "用户认证出错（AttributeError）");

    // 参数认证：替身 RequestUtils 组装表单请求，主进程经 mp-http 发出
    let (ok, message) = fx
        .bridge
        .check_user(Some("alpha"), Some(json!({"ALPHA_UID": "41"})))
        .await
        .unwrap();
    assert_eq!((ok, message.as_str()), (false, "拒绝"));
    let (ok, message) = fx
        .bridge
        .check_user(Some("alpha"), Some(json!({"ALPHA_UID": "42"})))
        .await
        .unwrap();
    assert_eq!((ok, message.as_str()), (true, "Alpha"));
    assert_eq!(fx.bridge.auth_level().await.unwrap(), 2);
    assert_eq!(fx.bridge.get_indexers().await.unwrap().len(), 2);
    assert_eq!(
        fx.bridge.get_indexer("u2.dmhy.org").await.unwrap().unwrap()["id"],
        json!("u2")
    );

    let request = fx.host.requests.lock().unwrap().last().cloned().unwrap();
    assert_eq!(request.method, "POST");
    assert_eq!(request.body.as_deref(), Some(&b"uid=42&site=alpha"[..]));
    assert_eq!(request.verify, json!(false));
    assert!(request.allow_redirects);
    assert_eq!(request.timeout, Some(Duration::from_secs(20)));
    let header = |name: &str| {
        request
            .headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.clone())
    };
    assert_eq!(header("User-Agent").as_deref(), Some("MoviePilot/test"));
    assert_eq!(header("Accept").as_deref(), Some("application/json"));
    // content_type=None 时用默认表单类型；requests 对表单体会改写 Content-Type
    assert!(
        header("Content-Type")
            .unwrap()
            .starts_with("application/x-www-form-urlencoded")
    );
    assert_eq!(header("Cookie").as_deref(), Some("pass=1; uid=7"));
    assert!(header("referer").is_none());
    let raw = fx.seen.lock().unwrap().last().cloned().unwrap();
    assert!(raw.starts_with("POST /auth HTTP/1.1"));
    assert!(raw.ends_with("uid=42&site=alpha"));

    // 扩展异常原样带回；不存在的方法
    match fx.bridge.get_indexer("boom.test").await {
        Err(BridgeError::Remote { kind, message }) => {
            assert_eq!((kind.as_str(), message.as_str()), ("ValueError", "boom"));
        }
        other => panic!("期望扩展异常，得到 {other:?}"),
    }
    let logs = fx.host.logs.lock().unwrap().clone();
    assert!(
        logs.iter()
            .any(|(level, text)| *level == HelperLogLevel::Info && text == "认证资源版本：9.9.1")
    );
    assert!(
        logs.iter()
            .any(|(level, text)| *level == HelperLogLevel::Error && text.contains("用户未认证"))
    );
    assert_eq!(fx.bridge.restart_count(), 0);
    fx.bridge.shutdown().await;
    assert_eq!(fx.bridge.state(), BridgeState::Stopped);
    assert!(matches!(
        fx.bridge.auth_level().await,
        Err(BridgeError::Unavailable(_))
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crash_restarts_and_state_resets() {
    let fx = start(true, |_| {}).await;
    let first = fx.bridge.wait_ready(Duration::from_secs(30)).await.unwrap();
    assert!(matches!(
        fx.bridge.get_indexer("crash.test").await,
        Err(BridgeError::Closed)
    ));
    let second = fx.bridge.wait_ready(Duration::from_secs(30)).await.unwrap();
    assert_ne!(first.pid, second.pid);
    assert_eq!(fx.bridge.restart_count(), 1);
    assert_eq!(fx.bridge.auth_level().await.unwrap(), 1);
    fx.bridge.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn call_timeout_does_not_restart_but_frozen_helper_does() {
    let fx = start(true, |settings| {
        settings.call_timeout = Duration::from_secs(1);
        settings.heartbeat_interval = Duration::from_millis(300);
        settings.heartbeat_timeout = Duration::from_millis(500);
    })
    .await;
    let first = fx.bridge.wait_ready(Duration::from_secs(30)).await.unwrap();
    // 单个调用卡住：调用超时，心跳仍在读线程里应答，不重启
    assert!(matches!(
        fx.bridge.get_indexer("hang.test").await,
        Err(BridgeError::Timeout(_))
    ));
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(fx.bridge.restart_count(), 0);
    assert_eq!(fx.bridge.auth_level().await.unwrap(), 1);

    // 整个进程停住：心跳超时，强杀重启
    let pid = first.pid.unwrap().to_string();
    let stopped = std::process::Command::new("kill")
        .args(["-STOP", &pid])
        .status()
        .unwrap();
    assert!(stopped.success());
    let mut waited = 0;
    while fx.bridge.restart_count() == 0 && waited < 100 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        waited += 1;
    }
    let second = fx.bridge.wait_ready(Duration::from_secs(30)).await.unwrap();
    assert_ne!(first.pid, second.pid);
    assert!(fx.bridge.restart_count() >= 1);
    fx.bridge.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_extension_fails_selfcheck() {
    let fx = start(false, |_| {}).await;
    // 机器繁忙时辅助进程可能几秒内还没启动完，等到自检给出结论再核对原因。
    let mut reason = String::new();
    for _ in 0..10 {
        let error = fx
            .bridge
            .wait_ready(Duration::from_secs(3))
            .await
            .unwrap_err();
        let BridgeError::Unavailable(latest) = error else {
            panic!("期望不可用");
        };
        reason = latest;
        if reason != "正在启动" {
            break;
        }
    }
    assert!(reason.contains("FileNotFoundError"), "{reason}");
    assert!(reason.contains("没有适用于 Python"), "{reason}");
    assert!(matches!(
        fx.bridge.state(),
        BridgeState::Failed(_) | BridgeState::Starting
    ));
    fx.bridge.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_on_request_reloads_extension() {
    let fx = start(true, |_| {}).await;
    let first = fx.bridge.wait_ready(Duration::from_secs(30)).await.unwrap();
    fx.bridge.restart();
    let mut second = fx.bridge.wait_ready(Duration::from_secs(30)).await.unwrap();
    for _ in 0..50 {
        if second.pid != first.pid {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        second = fx.bridge.wait_ready(Duration::from_secs(30)).await.unwrap();
    }
    assert_ne!(first.pid, second.pid);
    assert_eq!(fx.bridge.restart_count(), 0);
    fx.bridge.shutdown().await;
}

/// 用真资源包逐个接口跑通（不进 CI）：资源包只在一次性环境下载，HTTP 回调不联网、不做真实认证。
///
/// ```text
/// MP_SITEBRIDGE_TEST_PYTHON=/path/python3.14 MP_SITEBRIDGE_REAL_RESOURCES=/path/resources.v3 \
///     cargo test -p mp-sitebridge --test bridge real_resource_package -- --ignored --nocapture
/// ```
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "需要真资源包与 Python 3.14，见文档"]
async fn real_resource_package() {
    let resources = PathBuf::from(
        std::env::var_os("MP_SITEBRIDGE_REAL_RESOURCES").expect("MP_SITEBRIDGE_REAL_RESOURCES"),
    );
    let root = TempDir::new();
    let host = Arc::new(FakeHost {
        sites: vec![
            row(1, "audiences.me", 0, Some("c=1")),
            row(2, "example.org", 5, None),
        ],
        offline_http: true,
        ..FakeHost::default()
    });
    {
        let mut config = host.config.lock().unwrap();
        config.insert("VERSION_FLAG".into(), json!("v3"));
        config.insert("RESOURCE_VERSION_FLAG".into(), json!("v3"));
        config.insert("SITE_USER_AGENT".into(), json!(""));
        config.insert("USER_AGENT".into(), json!("MoviePilot/test"));
    }
    let mut settings = SiteBridgeSettings::new(python(), root.0.join("helper"), resources);
    settings.socket_dir.clone_from(&root.0);
    let bridge = SiteBridge::start(settings, Arc::clone(&host) as Arc<dyn HostServices>);
    let check = bridge.wait_ready(Duration::from_mins(1)).await.unwrap();
    println!("自检：{check:?}");
    assert!(check.extension.starts_with("sites.cpython-"));
    println!("auth_version={:?}", bridge.auth_version().await.unwrap());
    println!(
        "indexer_version={:?}",
        bridge.indexer_version().await.unwrap()
    );
    println!("auth_level={}", bridge.auth_level().await.unwrap());
    let indexsites = bridge.get_indexsites().await.unwrap();
    println!(
        "get_indexsites：{} 个",
        indexsites.as_object().map_or(0, Map::len)
    );
    assert!(indexsites.get("u2.dmhy.org").is_some());
    let authsites = bridge.get_authsites().await.unwrap();
    println!(
        "get_authsites：{} 个",
        authsites.as_object().map_or(0, Map::len)
    );
    println!(
        "get_indexers：{} 个",
        bridge.get_indexers().await.unwrap().len()
    );
    println!(
        "get_indexer(audiences.me)：{:?}",
        bridge.get_indexer("audiences.me").await.unwrap()
    );
    println!(
        "check(example.org)：{:?}",
        bridge.check("example.org").await.unwrap()
    );
    let (limited, reason) = bridge.check("example.org").await.unwrap();
    println!("check(example.org) 再次：{limited} {reason}");
    assert!(limited);
    println!(
        "check_user()：{:?}",
        bridge.check_user(None, None).await.unwrap()
    );
    println!(
        "check_user(audiences)：{:?}",
        bridge
            .check_user(
                Some("audiences"),
                Some(json!({"AUDIENCES_UID": "1", "AUDIENCES_PASSKEY": "test"}))
            )
            .await
            .unwrap()
    );
    for request in host.requests.lock().unwrap().iter() {
        println!(
            "HTTP 回调：{} {}（未联网）",
            request.method,
            request.url.split('?').next().unwrap_or_default()
        );
    }
    println!("配置读取：{:?}", host.config_reads.lock().unwrap());
    println!("SiteOper：{:?}", host.site_calls.lock().unwrap());
    bridge.shutdown().await;
}

#[test]
fn helper_unit_tests() {
    let helper = Path::new(env!("CARGO_MANIFEST_DIR")).join("helper");
    let output = std::process::Command::new(python())
        .arg("-B")
        .args(["-m", "unittest", "discover", "-s"])
        .arg(helper.join("tests"))
        .arg("-t")
        .arg(&helper)
        .current_dir(&helper)
        .output()
        .expect("运行 python3");
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// 浏览器长操作在独立的工作进程里：卡住时，资源包调用照常及时应答。
#[tokio::test]
async fn hung_browser_does_not_block_resource_calls() {
    let f = start(true, |_| {}).await;
    f.bridge.wait_ready(Duration::from_secs(20)).await.unwrap();
    let directory = f.root.0.join("browser");
    std::fs::create_dir_all(&directory).unwrap();
    let mut settings = BrowserSettings::new(python(), f.root.0.join("browser-helper"));
    settings.python_path =
        vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/browser")];
    let limits = BrowserLimits {
        max_concurrency: 1,
        queue_timeout: Duration::from_secs(20),
        operation_timeout: Duration::from_secs(20),
        close_timeout: Duration::from_secs(5),
    };
    let pool = BrowserPool::new(settings, Arc::new(move || limits.clone()));
    let page = BrowserPage {
        url: "https://pt.example.org/".into(),
        cookies: None,
        ua: Some("goto-hang".into()),
        proxy: None,
        headless: true,
        timeout: 30,
        humanize: true,
        human_preset: directory.display().to_string(),
        same_host: false,
    };
    let hung = tokio::spawn({
        let pool = pool.clone();
        async move { pool.render(&page).await }
    });
    let started = Instant::now();
    while std::fs::read_dir(&directory).unwrap().count() < 3 {
        assert!(started.elapsed() < Duration::from_secs(15), "浏览器未启动");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    for _ in 0..20 {
        tokio::time::timeout(Duration::from_secs(1), f.bridge.auth_level())
            .await
            .expect("资源包调用被浏览器阻塞")
            .unwrap();
    }
    assert!(!hung.is_finished());
    pool.shutdown().await;
    assert!(matches!(hung.await.unwrap(), Err(BrowserError::Cancelled)));
    f.bridge.shutdown().await;
}
