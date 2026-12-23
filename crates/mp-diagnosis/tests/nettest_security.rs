//! 网络测试的安全边界：内网跳转、固定连接、证书、体积与时限、日志。服务都是本机替身。

mod common;

use std::collections::BTreeSet;
use std::net::IpAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{Sandbox, settings};
use mp_config::Environment;
use mp_diagnosis::nettest::catalogue::{Rule, build_rules};
use mp_diagnosis::nettest::transport::{HttpReply, HttpRequest, HttpTransport, Route, Transport};
use mp_diagnosis::nettest::{NetworkSettings, NetworkTest, Outcome};
use mp_http::Verify;
use mp_image::dns::{BoxFuture, Resolver};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

const UNAUTHORIZED: &str = "测试目标发生了未授权跳转";

fn rules(values: &Value) -> Vec<Rule> {
    let env = Environment::new(Vec::<(String, String)>::new());
    let base = json!({"TMDB_API_KEY": "synthetic-tmdb-key"});
    let layers = [base.as_object().unwrap(), values.as_object().unwrap()];
    let modules = ["TheMovieDbModule", "WechatModule"].map(str::to_owned);
    build_rules(&settings(env, &layers), "v3.0.0", &BTreeSet::from(modules))
}

/// 按主机名返回固定地址，并记录查询过的主机。
#[derive(Default)]
struct Hosts {
    table: Vec<(&'static str, Vec<&'static str>)>,
    asked: Mutex<Vec<String>>,
}

impl Resolver for Hosts {
    fn resolve<'a>(&'a self, host: &'a str) -> BoxFuture<'a, Vec<IpAddr>> {
        self.asked.lock().unwrap().push(host.to_owned());
        let found = self.table.iter().find(|(name, _)| *name == host);
        let found = found.map(|(_, list)| list.iter().map(|ip| ip.parse().unwrap()).collect());
        Box::pin(async { found.unwrap_or_default() })
    }
}

/// 首次响应跳转到指定地址，其后都为 200；记录每次请求的线路。
struct Jump {
    location: &'static str,
    routes: Mutex<Vec<String>>,
}

impl Transport for Jump {
    fn send(&self, request: HttpRequest) -> BoxFuture<'_, Option<HttpReply>> {
        let mut routes = self.routes.lock().unwrap();
        routes.push(match request.route {
            Route::Direct(addresses) => format!("{addresses:?}"),
            Route::Proxy(proxy) => proxy,
            Route::Environment => "环境".to_owned(),
        });
        let first = routes.len() == 1;
        Box::pin(async move {
            Some(HttpReply {
                status: if first { 302 } else { 200 },
                location: first.then(|| self.location.to_owned()),
                found: false,
            })
        })
    }

    fn handshake(&self, _: HttpRequest) -> BoxFuture<'_, bool> {
        Box::pin(async { false })
    }
}

/// `github_codeload` 登记了两个主机，用来检查换主机后的地址。
async fn jump(
    first: Vec<&'static str>,
    second: Vec<&'static str>,
    network: NetworkSettings,
) -> (Outcome, Vec<String>) {
    let transport = Arc::new(Jump {
        location: "https://github.com/x",
        routes: Mutex::default(),
    });
    let hosts = Hosts {
        table: vec![("codeload.github.com", first), ("github.com", second)],
        ..Hosts::default()
    };
    let outcome = NetworkTest::new(Arc::clone(&transport) as _, Arc::new(hosts))
        .execute(&rules(&json!({})), &network, Some("github_codeload"), None)
        .await;
    let routes = transport.routes.lock().unwrap().clone();
    (outcome, routes)
}

#[tokio::test]
async fn redirects_never_reach_private_addresses() {
    let network = NetworkSettings::default;
    let (outcome, routes) = jump(vec!["1.1.1.1"], vec!["8.8.8.8"], network()).await;
    assert!(outcome.success);
    assert_eq!(routes, ["[1.1.1.1]", "[8.8.8.8]"], "连接固定在核对过的地址");

    // 登记过的主机也可能被解析到内网；多个地址里有一个不是公网就拒绝。
    for private in [
        vec!["127.0.0.1"],
        vec!["10.0.0.1"],
        vec!["169.254.169.254"],
        vec!["::1"],
        vec!["::ffff:192.168.1.1"],
        vec!["8.8.8.8", "192.168.1.1"],
        vec!["198.18.0.9"],
    ] {
        let (outcome, routes) = jump(vec!["1.1.1.1"], private.clone(), network()).await;
        assert_eq!(outcome.message, UNAUTHORIZED, "{private:?}");
        assert_eq!((outcome.elapsed, routes.len()), (None, 1), "{private:?}");
    }

    let allowed = NetworkSettings {
        private_ranges: vec!["10.0.0.0/8".to_owned()],
        ..network()
    };
    let (outcome, _) = jump(vec!["1.1.1.1"], vec!["10.0.0.1"], allowed.clone()).await;
    assert!(outcome.success, "管理员放行的网段");
    let (outcome, _) = jump(vec!["1.1.1.1"], vec!["172.16.0.1"], allowed).await;
    assert!(!outcome.success);
}

#[tokio::test]
async fn transparent_proxy_addresses_are_recognized() {
    let network = NetworkSettings::default;
    let (outcome, _) = jump(vec!["198.18.0.1"], vec!["198.19.255.9"], network()).await;
    assert!(outcome.success);
    // 只放行虚拟地址，不放行其他内网。
    let (outcome, _) = jump(vec!["198.18.0.1"], vec!["192.168.1.1"], network()).await;
    assert_eq!(outcome.message, UNAUTHORIZED);
}

#[tokio::test]
async fn proxied_requests_leave_resolution_to_the_proxy() {
    let proxy = "http://127.0.0.1:7890";
    let network = NetworkSettings {
        proxy: Some(proxy.to_owned()),
        ..NetworkSettings::default()
    };
    let (outcome, routes) = jump(Vec::new(), Vec::new(), network).await;
    assert!(outcome.success);
    assert_eq!(routes, [proxy, proxy]);
}

#[tokio::test]
async fn unresolved_hosts_are_unreachable() {
    let (outcome, routes) = jump(Vec::new(), Vec::new(), NetworkSettings::default()).await;
    assert_eq!(outcome.message, "GitHub 归档下载无法连接");
    assert!(outcome.elapsed.is_some() && routes.is_empty());
}

/// 永不返回的传输。
struct Stuck;

impl Transport for Stuck {
    fn send(&self, _: HttpRequest) -> BoxFuture<'_, Option<HttpReply>> {
        Box::pin(std::future::pending())
    }

    fn handshake(&self, _: HttpRequest) -> BoxFuture<'_, bool> {
        Box::pin(std::future::pending())
    }
}

#[tokio::test]
async fn the_whole_test_has_a_deadline() {
    let hosts = Hosts {
        table: vec![
            ("api.github.com", vec!["1.1.1.1"]),
            ("openws.work.weixin.qq.com", vec!["1.1.1.1"]),
        ],
        ..Hosts::default()
    };
    let test = NetworkTest::new(Arc::new(Stuck), Arc::new(hosts))
        .with_total_timeout(Duration::from_millis(50));
    let (rules, network) = (rules(&json!({})), NetworkSettings::default());
    for target in ["github_api", "wechat_bot_websocket"] {
        let outcome = test.execute(&rules, &network, Some(target), None).await;
        assert!(outcome.message.ends_with("无法连接"), "{target}");
        assert!(outcome.elapsed.unwrap() >= 50);
    }
}

/// 本机 TLS 服务：按路径返回，记录收到的请求。
struct Server {
    port: u16,
    ca: std::path::PathBuf,
    requests: Arc<Mutex<Vec<String>>>,
    sent: Arc<AtomicUsize>,
    _sandbox: Sandbox,
}

const HOST: &str = "mp.example.test";

async fn serve() -> Server {
    let certified = rcgen::generate_simple_self_signed(vec![HOST.to_owned()]).unwrap();
    let sandbox = Sandbox::new();
    sandbox.write("ca.pem", &certified.cert.pem());
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der());
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![certified.cert.der().clone()], key.into())
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = Server {
        port: listener.local_addr().unwrap().port(),
        ca: sandbox.0.join("ca.pem"),
        requests: Arc::default(),
        sent: Arc::default(),
        _sandbox: sandbox,
    };
    let (requests, sent) = (Arc::clone(&server.requests), Arc::clone(&server.sent));
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (acceptor, requests) = (acceptor.clone(), Arc::clone(&requests));
            let sent = Arc::clone(&sent);
            tokio::spawn(async move {
                let Ok(mut stream) = acceptor.accept(stream).await else {
                    return;
                };
                let mut head = Vec::new();
                while !head.windows(4).any(|end| end == b"\r\n\r\n") {
                    if stream.read_buf(&mut head).await.unwrap_or(0) == 0 {
                        return;
                    }
                }
                let head = String::from_utf8(head).unwrap();
                let path = head.split(' ').nth(1).unwrap().to_owned();
                requests.lock().unwrap().push(head);
                if path.starts_with("/endless") {
                    let head = b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n";
                    let _ = stream.write_all(head).await;
                    let chunk = vec![b'x'; 65536];
                    while stream.write_all(&chunk).await.is_ok() {
                        sent.fetch_add(chunk.len(), Ordering::SeqCst);
                    }
                    return;
                }
                let (status, extra) = match path.as_str() {
                    "/base/" => ("302 Found", "location: /base/next\r\n"),
                    "/out/" => ("302 Found", "location: https://127.0.0.1/admin\r\n"),
                    "/slow/" => {
                        tokio::time::sleep(Duration::from_mins(5)).await;
                        return;
                    }
                    _ => ("200 OK", ""),
                };
                let body = "欢迎使用 movIepIlot";
                let length = body.len();
                let reply = format!(
                    "HTTP/1.1 {status}\r\n{extra}content-length: {length}\r\nconnection: close\r\n\r\n{body}"
                );
                let _ = stream.write_all(reply.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    server
}

impl Server {
    /// 解析到本机的替身，只信任替身的证书。
    fn test(&self) -> NetworkTest {
        let hosts = Hosts {
            table: vec![(HOST, vec!["127.0.0.1"])],
            ..Hosts::default()
        };
        let transport = HttpTransport::new(Verify::CaFile(self.ca.clone()));
        NetworkTest::new(Arc::new(transport), Arc::new(hosts))
    }

    async fn run(&self, setting: &str, path: &str, target: &str) -> Outcome {
        let port = self.port;
        let rules = rules(&json!({
            setting: format!("https://{HOST}:{port}{path}"),
            "GITHUB_TOKEN": "synthetic-github-token",
        }));
        let network = NetworkSettings::default();
        self.test()
            .execute(&rules, &network, Some(target), None)
            .await
    }
}

/// 经真实的 TLS 连接完成测试：配置的主机可以在内网，同主机的重定向照常跟随。
#[tokio::test(flavor = "multi_thread")]
async fn configured_services_over_real_tls() {
    let server = serve().await;
    let outcome = server
        .run("MP_SERVER_HOST", "/base", "moviepilot_server")
        .await;
    assert_eq!(outcome.message, "");
    assert!(outcome.success);
    let paths: Vec<String> = {
        let requests = server.requests.lock().unwrap();
        let lines = requests
            .iter()
            .map(|head| head.lines().next().unwrap().to_owned());
        lines.collect()
    };
    assert_eq!(paths, ["GET /base/ HTTP/1.1", "GET /base/next HTTP/1.1"]);
    let outcome = server
        .run("MP_SERVER_HOST", "/out/", "moviepilot_server")
        .await;
    assert_eq!(outcome.message, UNAUTHORIZED);
}

/// 第三方加速代理收不到 GitHub 令牌；正文只读到找到文本为止。
#[tokio::test(flavor = "multi_thread")]
async fn accelerators_never_receive_the_github_token() {
    let server = serve().await;
    let outcome = server.run("GITHUB_PROXY", "/", "github_proxy_web").await;
    assert_eq!((outcome.success, outcome.message.as_str()), (true, ""));
    let requests = server.requests.lock().unwrap().join("\n");
    assert!(
        requests.starts_with("GET /https://github.com/jxxghp/"),
        "{requests}"
    );
    assert!(
        !requests.to_lowercase().contains("authorization"),
        "{requests}"
    );
    assert!(!requests.contains("synthetic-github-token"));
}

#[tokio::test(flavor = "multi_thread")]
async fn endless_bodies_are_cut_off() {
    let server = serve().await;
    let started = Instant::now();
    let outcome = server
        .run("GITHUB_PROXY", "/endless/", "github_proxy_raw")
        .await;
    assert_eq!(outcome.message, "Github加速代理已失效，请检查配置");
    assert!(started.elapsed() < Duration::from_secs(10), "没有等到时限");
    // 上限 4 MiB，另加连接两端的缓冲。
    let sent = server.sent.load(Ordering::SeqCst);
    assert!(sent < 32 * 1024 * 1024, "{sent}");
}

/// 证书不受信任时不能算作连通。
#[tokio::test(flavor = "multi_thread")]
async fn untrusted_certificates_are_rejected() {
    let server = serve().await;
    let hosts = Hosts {
        table: vec![(HOST, vec!["127.0.0.1"])],
        ..Hosts::default()
    };
    let rules = rules(&json!({"OCR_HOST": format!("https://{HOST}:{}", server.port)}));
    let test = NetworkTest::new(Arc::new(HttpTransport::default()), Arc::new(hosts));
    let network = NetworkSettings::default();
    let outcome = test
        .execute(&rules, &network, Some("ocr_service"), None)
        .await;
    assert_eq!(outcome.message, "验证码识别服务无法连接");
    assert!(server.requests.lock().unwrap().is_empty());
}

/// WebSocket 握手：只有正确升级才算连通。
#[tokio::test]
async fn websocket_requires_a_genuine_upgrade() {
    for (status, accept, want) in [
        ("101 Switching Protocols", None, true),
        ("101 Switching Protocols", Some("wrong"), false),
        ("200 OK", None, false),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.windows(4).any(|end| end == b"\r\n\r\n") {
                assert!(stream.read_buf(&mut head).await.unwrap() > 0);
            }
            let head = String::from_utf8(head).unwrap();
            let sent = head.lines().find_map(|line| {
                let (name, value) = line.split_once(": ")?;
                name.eq_ignore_ascii_case("sec-websocket-key")
                    .then_some(value)
            });
            let key = accept.map_or_else(|| accept_key(sent.unwrap()), str::to_owned);
            let reply = format!(
                "HTTP/1.1 {status}\r\nconnection: upgrade\r\nupgrade: websocket\r\nsec-websocket-accept: {key}\r\n\r\n"
            );
            let _ = stream.write_all(reply.as_bytes()).await;
            // 留着连接，由客户端关闭。
            let _ = stream.read(&mut [0; 16]).await;
        });
        let request = HttpRequest {
            post: false,
            url: format!("http://127.0.0.1:{port}/").parse().unwrap(),
            route: Route::Direct(vec!["127.0.0.1".parse().unwrap()]),
            headers: Vec::new(),
            expected: None,
            timeout: Duration::from_secs(20),
        };
        let connected = HttpTransport::default().handshake(request).await;
        assert_eq!(connected, want, "{status} {accept:?}");
        server.await.unwrap();
    }
}

/// RFC 6455 的应答值，与实现分开计算。
fn accept_key(key: &str) -> String {
    use base64::Engine as _;
    use sha1::Digest as _;
    let text = format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    base64::engine::general_purpose::STANDARD.encode(sha1::Sha1::digest(text))
}

/// 收集到内存的日志。
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<String>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Captured {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct Text<'a>(&'a mut String);
        impl tracing::field::Visit for Text<'_> {
            fn record_debug(&mut self, _: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                use std::fmt::Write as _;
                writeln!(self.0, "{value:?}").unwrap();
            }
        }
        event.record(&mut Text(&mut self.0.lock().unwrap()));
    }
}

/// 结果与日志都不含密钥、令牌、代理口令与请求路径。
#[tokio::test]
async fn results_and_logs_carry_no_secrets() {
    use tracing_subscriber::layer::SubscriberExt as _;
    let secrets = [
        "synthetic-tmdb-key",
        "synthetic-github-token",
        "synthetic-proxy-pw",
        "synthetic-query",
    ];
    let captured = Captured::default();
    let subscriber = tracing_subscriber::registry().with(captured.clone());
    // 进程级日志层：否则并行用例的线程先走到日志点时，`tracing` 会把它缓存成关闭，这里就收不到
    let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry());
    let _guard = tracing::subscriber::set_default(subscriber);
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = closed.local_addr().unwrap().port();
    drop(closed);
    let proxy = format!("http://user:{}@127.0.0.1:{port}", secrets[2]);
    let rules = rules(&json!({"PROXY_HOST": proxy, "GITHUB_TOKEN": secrets[1]}));
    let network = NetworkSettings {
        proxy: Some(proxy),
        ..NetworkSettings::default()
    };
    let mut messages = String::new();
    // 真实客户端经不可用的代理失败。
    let test = NetworkTest::new(
        Arc::new(HttpTransport::default()),
        Arc::new(Hosts::default()),
    );
    for target in ["tmdb_api", "github_api", "network_proxy"] {
        let outcome = test.execute(&rules, &network, Some(target), None).await;
        assert!(!outcome.success, "{target}");
        messages.push_str(&outcome.message);
    }
    // 被拦截的重定向。
    let transport = Jump {
        location: "https://evil.test/?token=synthetic-query",
        routes: Mutex::default(),
    };
    let test = NetworkTest::new(Arc::new(transport), Arc::new(Hosts::default()));
    let outcome = test.execute(&rules, &network, Some("tmdb_api"), None).await;
    messages.push_str(&outcome.message);
    messages.push_str(
        &rules
            .iter()
            .map(|rule| rule.target().address)
            .collect::<String>(),
    );
    let logged = captured.0.lock().unwrap().clone();
    assert!(logged.contains("拦截网络测试重定向"), "{logged}");
    for secret in secrets {
        assert!(!messages.contains(secret), "{messages}");
        assert!(!logged.contains(secret), "{logged}");
    }
}
