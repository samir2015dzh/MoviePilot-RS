//! 图片代理的安全测试：内网地址、DNS 重绑定、逐跳检查、凭据隔离、大小上限、缓存与日志。
//!
//! 目标都是本机替身。解析端口返回合成的公网地址，传输端口核对收到的正是检查过的地址，再把连接改到本机端口。

mod common;

use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Response, Uri};
use common::{Lookup, Script, TempDir, config, found, moved, sample, status};
use mp_image::cache::{ImageCache, cache_name};
use mp_image::dns::{BoxFuture, Resolver};
use mp_image::sign::{IMAGE_PROXY, sign_url};
use mp_image::transport::{
    HttpTransport, MAX_IMAGE_BYTES, Transport, TransportError, TransportRequest, TransportResponse,
};
use mp_image::{Image, ImageConfig, ImageProxy, ImageRequest};
use serde_json::json;

const PUBLIC: &str = "93.184.216.34";

/// 核对地址后把连接改到本机。
struct Loopback {
    expected: IpAddr,
}

impl Transport for Loopback {
    fn get(
        &self,
        mut request: TransportRequest,
    ) -> BoxFuture<'_, Result<TransportResponse, TransportError>> {
        assert_eq!(request.addresses, [self.expected], "{}", request.url);
        request.addresses = vec![Ipv4Addr::LOCALHOST.into()];
        HttpTransport.get(request)
    }
}

/// 每次解析依次返回不同的结果，最后一个重复使用。
struct Rebinding {
    answers: Vec<IpAddr>,
    calls: AtomicUsize,
}

impl Resolver for Rebinding {
    fn resolve<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Vec<IpAddr>> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let answer = self.answers[call.min(self.answers.len() - 1)];
        Box::pin(async move { vec![answer] })
    }
}

type Seen = Arc<Mutex<Vec<(String, HeaderMap)>>>;

/// 本机图片站，返回端口与收到的请求。
async fn site() -> (u16, Seen) {
    async fn serve(State(seen): State<Seen>, uri: Uri, headers: HeaderMap) -> Response<Body> {
        seen.lock()
            .unwrap()
            .push((uri.path().to_owned(), headers.clone()));
        let builder = Response::builder();
        let gzip = |bytes: usize| {
            use std::io::Write as _;
            let mut encoder =
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
            encoder.write_all(b"\x89PNG\r\n\x1a\n").unwrap();
            let zeros = vec![0; 1 << 20];
            for _ in 0..bytes >> 20 {
                encoder.write_all(&zeros).unwrap();
            }
            encoder.finish().unwrap()
        };
        match uri.path() {
            "/a.png" => builder.body(sample("png").into()),
            "/bomb" => builder
                .header("content-encoding", "gzip")
                .body(gzip(64 << 20).into()),
            "/large" => builder.body(vec![0; MAX_IMAGE_BYTES + 1].into()),
            "/redirect" => builder
                .status(302)
                .header("location", "/a.png")
                .header("set-cookie", "session=synthetic; Path=/")
                .body(Body::empty()),
            _ => builder.status(404).body(Body::empty()),
        }
        .unwrap()
    }
    let seen = Seen::default();
    let app = Router::new().fallback(serve).with_state(Arc::clone(&seen));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (port, seen)
}

fn get(url: &str) -> ImageRequest<'_> {
    ImageRequest {
        url,
        ..ImageRequest::default()
    }
}

fn allow(domains: &[&str]) -> ImageConfig {
    ImageConfig {
        allowed_domains: domains.iter().map(|d| (*d).to_owned()).collect(),
        secret: "synthetic-secret".to_owned(),
        ..config()
    }
}

fn proxy(dir: &TempDir, resolver: impl Resolver + 'static, transport: &Script) -> ImageProxy {
    ImageProxy::with_ports(&dir.0, Arc::new(resolver), Arc::new(transport.clone()))
}

fn png() -> TransportResponse {
    found(sample("png"))
}

#[tokio::test]
async fn connects_to_the_checked_address_even_if_dns_changes() {
    let dir = TempDir::new();
    let (port, seen) = site().await;
    let url = format!("http://rebind.example:{port}/redirect");
    let config = allow(&[&format!("http://rebind.example:{port}")]);
    let expected: IpAddr = PUBLIC.parse().unwrap();
    // 第二次解析起指向回环。整个抓取（含同主机重定向）只使用第一次检查过的地址。
    let resolver = Arc::new(Rebinding {
        answers: vec![expected, Ipv4Addr::LOCALHOST.into()],
        calls: AtomicUsize::new(0),
    });
    let proxy = ImageProxy::with_ports(
        &dir.0,
        Arc::clone(&resolver) as Arc<dyn Resolver>,
        Arc::new(Loopback { expected }),
    );
    let image = proxy.fetch(&config, get(&url)).await.unwrap();
    assert_eq!(image.mime, "image/png");
    assert_eq!(resolver.calls.load(Ordering::SeqCst), 1);
    let seen = seen.lock().unwrap();
    let paths: Vec<&str> = seen.iter().map(|(path, _)| path.as_str()).collect();
    assert_eq!(paths, ["/redirect", "/a.png"]);
    assert_eq!(seen[1].1["host"], format!("rebind.example:{port}"));
    assert_eq!(seen[1].1["cookie"], "session=synthetic");
    assert_eq!(seen[0].1["user-agent"], "synthetic-agent");
}

#[tokio::test(start_paused = true)]
async fn cached_dns_results_expire_and_are_checked_again() {
    let dir = TempDir::new();
    let transport = Script::default().on("https://rebind.example/a", Some(png()));
    let resolver = Rebinding {
        answers: vec![PUBLIC.parse().unwrap(), Ipv4Addr::LOCALHOST.into()],
        calls: AtomicUsize::new(0),
    };
    let proxy = proxy(&dir, resolver, &transport);
    let config = allow(&["rebind.example"]);
    let url = "https://rebind.example/a";
    assert!(proxy.fetch(&config, get(url)).await.is_some());
    tokio::time::advance(Duration::from_secs(119)).await;
    assert!(proxy.fetch(&config, get(url)).await.is_some());
    // 过期后重新解析到回环：即使图片已在磁盘缓存中也拒绝。
    tokio::time::advance(Duration::from_secs(2)).await;
    let cached = ImageRequest {
        use_cache: true,
        ..get(url)
    };
    assert_eq!(proxy.fetch(&config, cached).await, None);
    assert_eq!(transport.urls().len(), 2);
}

#[tokio::test]
async fn direct_connections_without_an_address_fail() {
    let request = TransportRequest {
        url: mp_http::Url::parse("http://localhost:1/a").unwrap(),
        addresses: Vec::new(),
        proxy: None,
        user_agent: String::new(),
        referer: None,
        cookie: None,
        timeout: Duration::from_secs(1),
    };
    let error = HttpTransport.get(request).await.unwrap_err();
    assert_eq!(error, TransportError::Unresolved);
}

#[tokio::test]
async fn internal_addresses_are_refused_on_every_path() {
    let internal = [
        "127.0.0.1",
        "0.0.0.0",
        "10.0.0.8",
        "172.16.3.4",
        "192.168.1.9",
        "169.254.169.254",
        "100.100.100.200",
        "168.63.129.16",
        "224.0.0.1",
        "::1",
        "::",
        "fe80::1",
        "fc00::1",
        "fd00:ec2::254",
        "::ffff:127.0.0.1",
        "::ffff:169.254.169.254",
        "::127.0.0.1",
        "64:ff9b::7f00:1",
        "64:ff9b::a9fe:a9fe",
        "64:ff9b:1::1",
        "2002:7f00:1::1",
    ];
    let dir = TempDir::new();
    for ip in internal {
        let bracketed = if ip.contains(':') {
            format!("[{ip}]")
        } else {
            ip.to_owned()
        };
        let literal = format!("http://{bracketed}/a");
        // 与公网地址混在一起也不行。
        let resolver = Lookup::default()
            .with("bad.example", ip)
            .with("mixed.example", PUBLIC)
            .with("mixed.example", ip)
            .with("start.example", PUBLIC);
        let transport = Script::default()
            .on(
                "http://start.example/dns",
                Some(moved("http://bad.example/a")),
            )
            .on(
                "http://start.example/mixed",
                Some(moved("//mixed.example/a")),
            )
            .on("http://start.example/literal", Some(moved(&literal)));
        let proxy = proxy(&dir, resolver, &transport);
        let config = allow(&["bad.example", "mixed.example", "start.example", &bracketed]);
        for url in ["http://bad.example/a", "http://mixed.example/a", &literal] {
            assert_eq!(proxy.fetch(&config, get(url)).await, None, "{url} {ip}");
            let image = proxy.fetch_internal(&config, url, None, false).await;
            assert_eq!(image, None, "{url} {ip}");
        }
        assert_eq!(transport.urls(), Vec::<String>::new(), "{ip}");
        for path in ["dns", "mixed", "literal"] {
            let url = format!("http://start.example/{path}");
            assert_eq!(proxy.fetch(&config, get(&url)).await, None, "{path} {ip}");
            let image = proxy.fetch_internal(&config, &url, None, false).await;
            assert_eq!(image, None, "{path} {ip}");
        }
        assert!(
            transport.urls().iter().all(|u| u.contains("start.example")),
            "{ip}: {:?}",
            transport.urls()
        );
    }
}

#[tokio::test]
async fn unusual_literals_are_refused() {
    let dir = TempDir::new();
    let transport = Script::default();
    let proxy = proxy(&dir, Lookup::default(), &transport);
    for host in [
        "2130706433",
        "0x7f000001",
        "0x7f.1",
        "0177.0.0.1",
        "127.1",
        "\u{ff11}\u{ff12}\u{ff17}.0.0.1",
        "127\u{3002}0\u{3002}0\u{3002}1",
        "[::ffff:7f00:1]",
        "localhost",
        "localhost.",
    ] {
        let url = format!("http://{host}/a");
        assert_eq!(
            proxy.fetch(&allow(&[host]), get(&url)).await,
            None,
            "{host}"
        );
    }
    assert!(transport.urls().is_empty());
}

#[tokio::test]
async fn trusted_hosts_and_signatures_do_not_extend_to_redirects() {
    let dir = TempDir::new();
    let resolver = Lookup::default()
        .with("emby.lan", "192.168.1.5")
        .with("other.lan", "192.168.1.6");
    let transport = Script::default()
        .on("http://emby.lan:8096/a", Some(png()))
        .on("http://emby.lan:8096/r", Some(moved("http://other.lan/a")))
        .on(
            "http://emby.lan:8096/p",
            Some(moved("http://emby.lan:9000/a")),
        )
        .on("http://other.lan/a", Some(png()))
        .on("http://other.lan/r", Some(moved("/a")));
    let proxy = proxy(&dir, resolver, &transport);
    let config = ImageConfig {
        trusted_hosts: vec!["emby.lan:8096".to_owned()],
        ..allow(&[])
    };
    let sign = |url: &str| sign_url(url, &config.secret, IMAGE_PROXY);
    // 受信主机与有效签名可以访问内网，且连接到解析出的地址。
    assert!(
        proxy
            .fetch(&config, get("http://emby.lan:8096/a"))
            .await
            .is_some()
    );
    assert!(
        proxy
            .fetch(&config, get(&sign("http://other.lan/a")))
            .await
            .is_some()
    );
    let addresses: Vec<_> = transport
        .requests
        .lock()
        .unwrap()
        .drain(..)
        .map(|r| r.addresses[0].to_string())
        .collect();
    assert_eq!(addresses, ["192.168.1.5", "192.168.1.6"]);
    // 同一主机的其他端口、没有签名、签名后被改写的都不行。
    for url in [
        "http://emby.lan:9000/a".to_owned(),
        "http://other.lan/a".to_owned(),
        sign("http://other.lan/a").replace("/a#", "/b#"),
        sign_url("http://other.lan/a", "another-secret", IMAGE_PROXY),
        sign_url(
            "http://other.lan/a",
            &config.secret,
            "wechat-notification-image",
        ),
    ] {
        assert_eq!(proxy.fetch(&config, get(&url)).await, None, "{url}");
    }
    assert!(transport.urls().is_empty());
    // 重定向目标按自己的地址检查，原图的信任不延续。
    for url in [
        "http://emby.lan:8096/r".to_owned(),
        "http://emby.lan:8096/p".to_owned(),
        sign("http://other.lan/r"),
    ] {
        assert_eq!(proxy.fetch(&config, get(&url)).await, None, "{url}");
    }
    assert_eq!(transport.urls().len(), 3);
}

#[tokio::test]
async fn credentials_stay_with_their_origin() {
    let dir = TempDir::new();
    let resolver = Lookup::default()
        .with("img1.doubanio.com", PUBLIC)
        .with("cdn.example", "93.184.216.35");
    let with_cookie = |location: &str| TransportResponse {
        set_cookie: vec!["session=synthetic; Path=/".to_owned()],
        ..moved(location)
    };
    let transport = Script::default()
        .on("https://img1.doubanio.com/1", Some(with_cookie("/2")))
        .on(
            "https://img1.doubanio.com/2",
            Some(with_cookie("https://cdn.example/3")),
        )
        .on(
            "https://cdn.example/3",
            Some(with_cookie("http://cdn.example/4")),
        )
        .on(
            "http://cdn.example/4",
            Some(moved("https://img1.doubanio.com/5")),
        )
        .on("https://img1.doubanio.com/5", Some(png()));
    let proxy = proxy(&dir, resolver, &transport);
    let image = proxy
        .fetch(
            &allow(&["doubanio.com"]),
            get("https://img1.doubanio.com/1"),
        )
        .await;
    assert!(image.is_some());
    let requests = transport.requests.lock().unwrap();
    let sent: Vec<_> = requests
        .iter()
        .map(|r| (r.cookie.as_deref(), r.referer.is_some()))
        .collect();
    // 换主机、降级到 http 都清空，回到原主机也不恢复。
    assert_eq!(
        sent,
        [
            (None, true),
            (Some("session=synthetic"), true),
            (None, false),
            (None, false),
            (None, false),
        ]
    );
}

#[tokio::test]
async fn bodies_are_cut_off_while_reading() {
    let dir = TempDir::new();
    let (port, seen) = site().await;
    let proxy = ImageProxy::with_ports(
        &dir.0,
        Arc::new(Lookup::default().with("big.example", PUBLIC)),
        Arc::new(Loopback {
            expected: PUBLIC.parse().unwrap(),
        }),
    );
    let config = allow(&[&format!("http://big.example:{port}")]);
    for path in ["bomb", "large"] {
        let url = format!("http://big.example:{port}/{path}");
        assert_eq!(proxy.fetch(&config, get(&url)).await, None, "{path}");
        let request = TransportRequest {
            url: mp_http::Url::parse(&url).unwrap(),
            addresses: vec![Ipv4Addr::LOCALHOST.into()],
            proxy: None,
            user_agent: String::new(),
            referer: None,
            cookie: None,
            timeout: Duration::from_secs(20),
        };
        let error = HttpTransport.get(request).await.unwrap_err();
        assert_eq!(error, TransportError::TooLarge, "{path}");
    }
    // 超限不重试：每个地址经代理一次、直接请求一次。
    assert_eq!(seen.lock().unwrap().len(), 4);
    assert!(!dir.0.join("images").exists());
}

#[tokio::test(start_paused = true)]
async fn slow_upstreams_are_given_up() {
    struct Stuck;
    impl Transport for Stuck {
        fn get(
            &self,
            _: TransportRequest,
        ) -> BoxFuture<'_, Result<TransportResponse, TransportError>> {
            Box::pin(std::future::pending())
        }
    }
    let dir = TempDir::new();
    let resolver = Lookup::default().with("slow.example", PUBLIC);
    let proxy = ImageProxy::with_ports(&dir.0, Arc::new(resolver), Arc::new(Stuck));
    let started = tokio::time::Instant::now();
    let image = proxy
        .fetch(&allow(&["slow.example"]), get("https://slow.example/a"))
        .await;
    assert_eq!(image, None);
    assert!(started.elapsed() <= Duration::from_secs(125));
}

#[tokio::test]
async fn internal_fetch_allows_public_trusted_and_listed_ranges() {
    let dir = TempDir::new();
    let resolver = Lookup::default()
        .with("public.example", PUBLIC)
        .with("fake.example", "198.18.0.7")
        .with("emby.lan", "192.168.1.5");
    let mut transport = Script::default();
    for url in [
        "https://public.example/a",
        "https://fake.example/a",
        "http://emby.lan/a",
    ] {
        transport = transport.on(url, Some(png()));
    }
    let proxy = proxy(&dir, resolver, &transport);
    let plain = allow(&[]);
    let open = ImageConfig {
        allowed_private_ranges: vec!["198.18.0.0/15".to_owned()],
        trusted_hosts: vec!["emby.lan".to_owned()],
        ..allow(&[])
    };
    for (config, url, expected) in [
        (&plain, "https://public.example/a", true),
        (&plain, "https://fake.example/a", false),
        (&open, "https://fake.example/a", true),
        (&plain, "http://emby.lan/a", false),
        (&open, "http://emby.lan/a", true),
        (&open, "file:///etc/passwd", false),
        (&open, "https://user@public.example/a", false),
    ] {
        let image = proxy.fetch_internal(config, url, None, false).await;
        assert_eq!(image.is_some(), expected, "{url}");
    }
}

#[tokio::test]
async fn cache_hits_still_need_permission() {
    let dir = TempDir::new();
    let resolver = Lookup::default().with("img.example", PUBLIC);
    let url = "https://img.example/a.png";
    let transport = Script::default()
        .on(url, Some(png()))
        .on(url, Some(status(500)));
    let proxy = proxy(&dir, resolver, &transport);
    let cached = ImageRequest {
        use_cache: true,
        ..get(url)
    };
    let image = proxy.fetch(&allow(&["img.example"]), cached).await;
    assert_eq!(proxy.fetch(&allow(&["img.example"]), cached).await, image);
    assert_eq!(transport.urls().len(), 1);
    assert_eq!(proxy.fetch(&allow(&["other.example"]), cached).await, None);
}

/// 不用缓存的请求既不读也不写缓存。
#[tokio::test]
async fn uncached_requests_leave_no_files() {
    let dir = TempDir::new();
    let resolver = Lookup::default().with("img.example", PUBLIC);
    let url = "https://img.example/a.png";
    let transport = Script::default().on(url, Some(png()));
    let proxy = proxy(&dir, resolver, &transport);
    let config = allow(&["img.example"]);
    assert!(proxy.fetch(&config, get(url)).await.is_some());
    let cached = ImageCache::new(&dir.0).read(url);
    assert_eq!(cached, None);
}

#[test]
fn cache_files_are_named_by_hash_and_never_follow_links() {
    use std::os::unix::fs::symlink;

    let root = TempDir::new();
    let cache = ImageCache::new(&root.0.join("cache"));
    let images = root.0.join("cache/images");
    let outside = root.0.join("outside");
    std::fs::write(&outside, b"secret").unwrap();
    for url in [
        "https://a.example/../../etc/passwd",
        "https://a.example/a.php%00.jpg",
        "https://a.example/a.html?/../x",
    ] {
        cache.write(url, b"content").unwrap();
        assert_eq!(cache.read(url).unwrap(), b"content");
        let name = cache_name(url);
        let digest = name.strip_prefix("proxy_").unwrap();
        assert!(digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(images.join(name).is_file());
    }
    // 没有留下临时文件。
    assert_eq!(std::fs::read_dir(&images).unwrap().count(), 3);
    // 缓存文件被换成链接：不读取，写入时替换链接本身。
    let url = "https://a.example/link";
    symlink(&outside, images.join(cache_name(url))).unwrap();
    assert_eq!(cache.read(url), None);
    cache.write(url, b"new").unwrap();
    assert_eq!(cache.read(url).unwrap(), b"new");
    assert_eq!(std::fs::read(&outside).unwrap(), b"secret");
    // 目录、管道与过大的文件当作没有缓存。
    let name = |url: &str| images.join(cache_name(url));
    std::fs::create_dir(name("dir")).unwrap();
    assert_eq!(cache.read("dir"), None);
    assert!(cache.write("dir", b"x").is_err());
    let file = std::fs::File::create(name("big")).unwrap();
    file.set_len(MAX_IMAGE_BYTES as u64 + 1).unwrap();
    assert_eq!(cache.read("big"), None);
    // 整个目录是链接时拒绝读写。
    let linked = ImageCache::new(&root.0.join("linked"));
    std::fs::create_dir(root.0.join("linked")).unwrap();
    symlink(&images, root.0.join("linked/images")).unwrap();
    assert_eq!(linked.read(url), None);
    assert!(linked.write(url, b"x").is_err());
    assert!(linked.remove_expired(0).is_err());
}

#[test]
fn expired_files_are_removed_without_following_links() {
    use std::os::unix::fs::symlink;
    use std::time::SystemTime;

    let root = TempDir::new();
    let cache = ImageCache::new(&root.0);
    assert_eq!(cache.remove_expired(7).unwrap(), 0);
    let images = root.0.join("images");
    let outside = root.0.join("outside");
    let create = |path: &std::path::Path, days: u64| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = std::fs::File::create(path).unwrap();
        let age = Duration::from_secs(days * 86_400 + 60);
        file.set_modified(SystemTime::now() - age).unwrap();
    };
    create(&images.join("fresh"), 7);
    create(&images.join("old"), 8);
    // Python 旧版按路径分目录存放。
    create(&images.join("t/p/old.jpg"), 30);
    create(&images.join("keep/fresh.jpg"), 0);
    create(&outside.join("old"), 30);
    symlink(&outside, images.join("dir-link")).unwrap();
    symlink(outside.join("old"), images.join("file-link")).unwrap();
    assert_eq!(cache.remove_expired(7).unwrap(), 2);
    let mut left: Vec<_> = std::fs::read_dir(&images)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(left, ["dir-link", "file-link", "fresh", "keep"]);
    assert!(outside.join("old").exists());
}

#[tokio::test]
async fn unwritable_cache_does_not_break_the_response() {
    let dir = TempDir::new();
    std::fs::write(dir.0.join("images"), b"not a directory").unwrap();
    let url = "https://img.example/a";
    let transport = Script::default().on(url, Some(png()));
    let proxy = proxy(
        &dir,
        Lookup::default().with("img.example", PUBLIC),
        &transport,
    );
    let image = proxy.fetch(&allow(&["img.example"]), get(url)).await;
    assert_eq!(image.map(|i: Image| i.mime), Some("image/png"));
}

#[tokio::test]
async fn proxied_requests_still_check_local_resolution() {
    let dir = TempDir::new();
    let lookup = Lookup::new(&json!({"img.example": [PUBLIC], "lan.example": ["10.0.0.1"]}));
    let transport = Script::default().on("https://img.example/a", Some(png()));
    let proxy = proxy(&dir, lookup, &transport);
    let config = ImageConfig {
        proxy: Some("http://proxy.example:7890".to_owned()),
        ..allow(&["img.example", "lan.example"])
    };
    let request = |url| ImageRequest {
        proxy: Some(true),
        ..get(url)
    };
    assert!(
        proxy
            .fetch(&config, request("https://img.example/a"))
            .await
            .is_some()
    );
    assert!(
        proxy
            .fetch(&config, request("https://lan.example/a"))
            .await
            .is_none()
    );
    let requests = transport.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].proxy, config.proxy);
}

/// 同来源跳转时 Cookie 按设置的先后发送，每次都一样。
#[tokio::test]
async fn cookies_are_sent_in_the_order_they_were_set() {
    for _ in 0..20 {
        let dir = TempDir::new();
        let start = TransportResponse {
            set_cookie: ["d=1", "a=2", "c=3", "b=4", "a=5"]
                .map(str::to_owned)
                .into(),
            ..moved("/b")
        };
        let transport = Script::default().on("https://img.example/a", Some(start));
        let resolver = Lookup::default().with("img.example", PUBLIC);
        let config = allow(&["img.example"]);
        proxy(&dir, resolver, &transport)
            .fetch(&config, get("https://img.example/a"))
            .await;
        let requests = transport.requests.lock().unwrap();
        assert_eq!(requests[1].cookie.as_deref(), Some("d=1; a=5; c=3; b=4"));
    }
}

/// 直连失败时改走系统代理；站点明确拒绝、没有配置代理时不重试。
#[tokio::test]
async fn failed_direct_requests_fall_back_to_the_system_proxy() {
    let url = "https://image.example/a.png";
    let system = Some("http://proxy.example:7890".to_owned());
    for (first, configured, expected) in [
        (None, system.clone(), true),
        (None, None, false),
        (Some(status(403)), system, false),
    ] {
        let dir = TempDir::new();
        let direct = first.clone();
        let mut script = Script::default();
        for _ in 0..2 {
            script = script.on(url, direct.clone());
        }
        let script = script.on(url, Some(png()));
        let config = ImageConfig {
            proxy: configured,
            ..allow(&["image.example"])
        };
        let resolver = Lookup::default().on("image.example", &[PUBLIC]);
        let request = ImageRequest {
            proxy: Some(false),
            ..get(url)
        };
        let image = proxy(&dir, resolver, &script).fetch(&config, request).await;
        assert_eq!(image.is_some(), expected, "{first:?}");
        let used: Vec<bool> = {
            let requests = script.requests.lock().unwrap();
            requests.iter().map(|r| r.proxy.is_some()).collect()
        };
        if expected {
            assert_eq!(used, [false, false, true]);
        } else {
            assert!(!used.contains(&true));
        }
    }
}
