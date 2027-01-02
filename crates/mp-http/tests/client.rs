//! 客户端行为测试：只连本机临时服务（axum、手写 TCP/TLS/代理服务），不访问外网。
//!
//! 所有客户端都关闭 `trust_env`，避免测试环境里的 `HTTP(S)_PROXY` 影响结果。

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::{Query, Request};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response as AxumResponse};
use axum::routing::{any, get};
use mp_http::{
    Body, ClientOptions, ErrorKind, HttpClient, HttpError, Method, Pin, RequestOptions, Verify,
    cookie_parse,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tracing::Instrument;
use tracing_subscriber::layer::SubscriberExt;

fn options() -> ClientOptions {
    ClientOptions {
        trust_env: false,
        ..ClientOptions::default()
    }
}

async fn echo(request: Request) -> axum::Json<Value> {
    let (parts, body) = request.into_parts();
    let headers: Vec<(String, String)> = parts
        .headers
        .iter()
        .map(|(k, v)| {
            (
                k.as_str().to_owned(),
                String::from_utf8_lossy(v.as_bytes()).into_owned(),
            )
        })
        .collect();
    let body = axum::body::to_bytes(body, usize::MAX)
        .await
        .unwrap_or_default();
    axum::Json(json!({
        "method": parts.method.as_str(),
        "uri": parts.uri.to_string(),
        "headers": headers,
        "body": String::from_utf8_lossy(&body),
    }))
}

fn redirect(status: StatusCode, location: &str) -> AxumResponse {
    (status, [(header::LOCATION, location.to_owned())]).into_response()
}

async fn serve(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// 响应超过上限时报错，不论有没有声明长度；刚好等于上限的正常返回。
#[tokio::test]
async fn bodies_over_the_limit_are_refused() {
    let chunked = || async {
        let chunks = (0..4).map(|_| Ok::<_, std::io::Error>("0123456789"));
        axum::body::Body::from_stream(futures_util::stream::iter(chunks))
    };
    let app = Router::new()
        .route("/declared", get(|| async { "0".repeat(40) }))
        .route("/chunked", get(chunked));
    let base = serve(app).await;
    for (limit, fits) in [(39, false), (40, true)] {
        let client = HttpClient::new(ClientOptions {
            max_body: limit,
            ..options()
        });
        for path in ["declared", "chunked"] {
            let url = format!("{base}/{path}");
            let result = client
                .request(Method::GET, &url, RequestOptions::default())
                .await;
            match result {
                Ok(response) => assert!(fits && response.bytes().len() == 40, "{path}"),
                Err(error) => {
                    let refused = matches!(error, HttpError::TooLarge(size) if size == limit);
                    assert!(!fits && refused, "{path} {error}");
                }
            }
        }
    }
}

async fn app_server() -> String {
    let app = Router::new()
        .route("/echo", any(echo))
        .route(
            "/r302",
            any(|| async { redirect(StatusCode::FOUND, "/echo") }),
        )
        .route(
            "/r301",
            any(|| async { redirect(StatusCode::MOVED_PERMANENTLY, "/echo") }),
        )
        .route(
            "/r307",
            any(|| async { redirect(StatusCode::TEMPORARY_REDIRECT, "/echo") }),
        )
        .route(
            "/loop",
            get(|| async { redirect(StatusCode::FOUND, "/loop") }),
        )
        .route(
            "/to",
            get(|Query(q): Query<Vec<(String, String)>>| async move {
                redirect(StatusCode::FOUND, &q[0].1)
            }),
        )
        .route(
            "/login",
            get(|| async {
                (
                    StatusCode::FOUND,
                    [
                        (header::LOCATION, "/echo"),
                        (header::SET_COOKIE, "sid=s1; Path=/"),
                    ],
                )
            }),
        )
        .route(
            "/slow",
            get(|| async {
                tokio::time::sleep(Duration::from_secs(3)).await;
                "late"
            }),
        )
        .route(
            "/gbk",
            get(|| async {
                let (bytes, _, _) =
                    encoding_rs::GBK.encode("<html><body>中文页面内容测试，国标编码</body></html>");
                ([(header::CONTENT_TYPE, "text/html")], bytes.into_owned())
            }),
        );
    serve(app).await
}

fn header_of(echo: &Value, name: &str) -> Option<String> {
    echo["headers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p[0].as_str().unwrap().eq_ignore_ascii_case(name))
        .map(|p| p[1].as_str().unwrap().to_owned())
}

#[tokio::test]
async fn default_headers_cookies_and_correlation_id() {
    let base = app_server().await;
    let client = HttpClient::new(ClientOptions {
        ua: Some(" MP-Test/1 ".into()),
        referer: Some("http://r.example/".into()),
        accept_type: Some("application/json".into()),
        cookies: Some(cookie_parse("a=1; b=x=y")),
        ..options()
    });
    let (layer, _handle) = mp_log::LogBuilder::new().no_console().build();
    // 进程级日志层：否则并行用例的线程先走到日志点时，`tracing` 会把它缓存成关闭，这里就收不到
    let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry());
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer));
    let span = tracing::info_span!(target: "moviepilot", "request", correlation_id = "cid-42");
    let echo: Value = client
        .get_json(&format!("{base}/echo?x=1"))
        .instrument(span)
        .await
        .unwrap();
    assert_eq!(echo["method"], "GET");
    assert_eq!(echo["uri"], "/echo?x=1");
    assert_eq!(header_of(&echo, "user-agent").as_deref(), Some("MP-Test/1"));
    assert_eq!(
        header_of(&echo, "content-type").as_deref(),
        Some(mp_http::DEFAULT_CONTENT_TYPE)
    );
    assert_eq!(
        header_of(&echo, "accept").as_deref(),
        Some("application/json")
    );
    assert_eq!(
        header_of(&echo, "referer").as_deref(),
        Some("http://r.example/")
    );
    assert_eq!(header_of(&echo, "cookie").as_deref(), Some("a=1; b=x=y"));
    assert_eq!(header_of(&echo, "x-request-id").as_deref(), Some("cid-42"));

    // 没有关联 ID 的上下文不发送；请求级请求头替换实例请求头；请求级 Cookie 与实例 Cookie 合并。
    let response = client
        .request(
            Method::GET,
            &format!("{base}/echo"),
            RequestOptions {
                params: vec![("q".into(), "中 文".into())],
                headers: Some(vec![("X-Only".into(), "1".into())]),
                cookies: Some(cookie_parse("b=2; c=3")),
                ..RequestOptions::default()
            },
        )
        .await
        .unwrap();
    let echo: Value = response.json().unwrap();
    assert_eq!(echo["uri"], "/echo?q=%E4%B8%AD+%E6%96%87");
    assert_eq!(header_of(&echo, "x-only").as_deref(), Some("1"));
    assert_eq!(header_of(&echo, "user-agent"), None);
    assert_eq!(header_of(&echo, "x-request-id"), None);
    assert_eq!(header_of(&echo, "cookie").as_deref(), Some("a=1; b=2; c=3"));

    // 实例请求头可更新。
    client.update_headers([("User-Agent".to_owned(), "MP-Test/2".to_owned())]);
    let echo: Value = client.get_json(&format!("{base}/echo")).await.unwrap();
    assert_eq!(header_of(&echo, "user-agent").as_deref(), Some("MP-Test/2"));
}

#[tokio::test]
async fn bodies_and_helpers() {
    let base = app_server().await;
    let client = HttpClient::new(options());
    let echo: Value = client
        .post_json(&format!("{base}/echo"), None)
        .await
        .unwrap();
    assert_eq!(echo["method"], "POST");
    assert_eq!(echo["body"], "{}");
    // 实例已有 Content-Type 时 JSON 正文沿用它（httpx 行为）。
    assert_eq!(
        header_of(&echo, "content-type").as_deref(),
        Some(mp_http::DEFAULT_CONTENT_TYPE)
    );

    let json_client = HttpClient::new(ClientOptions {
        headers: Some(vec![("X-A".into(), Some("1".into()))]),
        ..options()
    });
    let echo: Value = json_client
        .post_json(&format!("{base}/echo"), Some(json!({"k": "值"})))
        .await
        .unwrap();
    assert_eq!(echo["body"], r#"{"k":"值"}"#);
    assert_eq!(
        header_of(&echo, "content-type").as_deref(),
        Some("application/json")
    );

    let response = client
        .post(
            &format!("{base}/echo"),
            Body::Form(vec![("a".into(), "1 2".into()), ("b".into(), "中".into())]),
        )
        .await
        .unwrap();
    assert_eq!(
        response.json::<Value>().unwrap()["body"],
        "a=1+2&b=%E4%B8%AD"
    );

    let text = client.get_text(&format!("{base}/echo")).await.unwrap();
    assert!(text.starts_with('{'));

    let streamed = client
        .request_stream(
            Method::GET,
            &format!("{base}/echo"),
            RequestOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(streamed.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(&streamed.bytes().await.unwrap()).unwrap();
    assert_eq!(body["method"], "GET");

    // 未声明编码的国标页面按探测结果解码。
    let page = client.get(&format!("{base}/gbk")).await.unwrap();
    assert!(
        page.decoded_html(mp_http::DetectMode::default())
            .contains("中文页面内容测试")
    );
}

#[tokio::test]
async fn invalid_headers_are_rejected_before_sending() {
    let client = HttpClient::new(ClientOptions {
        headers: Some(vec![
            ("X-Ok".into(), Some("1".into())),
            ("X-Bad".into(), Some(" padded".into())),
            ("X-Cn".into(), Some("中文".into())),
        ]),
        ..options()
    });
    // 目标端口不会被连接：请求头校验先失败。
    let err = client.get("http://127.0.0.1:9/").await.unwrap_err();
    match err {
        HttpError::InvalidHeader { names } => assert_eq!(names, ["X-Bad", "X-Cn"]),
        other => panic!("{other:?}"),
    }
    let err = HttpClient::new(options())
        .get("ftp://127.0.0.1/")
        .await
        .unwrap_err();
    assert!(matches!(err, HttpError::InvalidUrl(_)));
}

#[tokio::test]
async fn pinned_address_is_used_instead_of_dns() {
    let base = app_server().await;
    let port = base.rsplit(':').next().unwrap();
    let url = format!("http://pinned.example.invalid:{port}/echo");
    let pinned = |host: &str| {
        HttpClient::new(ClientOptions {
            // 固定地址时忽略代理与环境代理，跟随重定向也不生效。
            proxy: Some("http://127.0.0.1:1".to_owned()),
            trust_env: true,
            pin: Some(Pin {
                host: host.to_owned(),
                addresses: vec![[127, 0, 0, 1].into()],
            }),
            ..ClientOptions::default()
        })
    };
    let client = pinned("pinned.example.invalid");
    assert_eq!(client.proxy(), None);
    let echo: Value = client.get_json(&url).await.unwrap();
    assert_eq!(
        header_of(&echo, "host").unwrap(),
        format!("pinned.example.invalid:{port}")
    );
    let moved = client
        .get(&format!("http://pinned.example.invalid:{port}/r302"))
        .await
        .unwrap();
    assert!(moved.status().is_redirection(), "{}", moved.status());
    // 换了主机就不能沿用检查过的地址。
    let other = pinned("other.example.invalid").get(&url).await.unwrap_err();
    assert!(
        matches!(other, mp_http::HttpError::InvalidUrl(_)),
        "{other}"
    );
}

#[tokio::test]
async fn redirects_follow_httpx_rules() {
    let base = app_server().await;
    let other = app_server().await;
    let client = HttpClient::new(options());
    let post = |path: &str, body: Body| {
        let url = format!("{base}{path}");
        let client = &client;
        async move {
            client
                .request(
                    Method::POST,
                    &url,
                    RequestOptions {
                        body,
                        headers: Some(vec![("Authorization".into(), "Bearer t".into())]),
                        ..RequestOptions::default()
                    },
                )
                .await
                .unwrap()
        }
    };

    for path in ["/r302", "/r301"] {
        let response = post(path, Body::Bytes(b"payload".to_vec())).await;
        assert_eq!(response.url().path(), "/echo");
        let echo: Value = response.json().unwrap();
        assert_eq!(echo["method"], "GET", "{path}");
        assert_eq!(echo["body"], "", "{path}");
        assert_eq!(
            header_of(&echo, "authorization").as_deref(),
            Some("Bearer t")
        );
    }
    let echo: Value = post("/r307", Body::Bytes(b"payload".to_vec()))
        .await
        .json()
        .unwrap();
    assert_eq!(echo["method"], "POST");
    assert_eq!(echo["body"], "payload");

    // 跨源重定向去掉 Authorization。
    let response = client
        .request(
            Method::GET,
            &format!("{base}/to?u={other}/echo"),
            RequestOptions {
                headers: Some(vec![("Authorization".into(), "Bearer t".into())]),
                ..RequestOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(response.url().as_str(), format!("{other}/echo"));
    assert_eq!(header_of(&response.json().unwrap(), "authorization"), None);

    // 不跟随时返回 3xx 本身。
    let response = client
        .request(
            Method::GET,
            &format!("{base}/r302"),
            RequestOptions {
                follow_redirects: Some(false),
                ..RequestOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FOUND);
    let no_follow = HttpClient::new(ClientOptions {
        follow_redirects: false,
        ..options()
    });
    assert_eq!(
        no_follow
            .get(&format!("{base}/r302"))
            .await
            .unwrap()
            .status(),
        StatusCode::FOUND
    );

    let err = client.get(&format!("{base}/loop")).await.unwrap_err();
    assert!(matches!(err, HttpError::TooManyRedirects(20)));
}

#[tokio::test]
async fn redirect_cookies_and_session_mode() {
    let base = app_server().await;
    let client = HttpClient::new(ClientOptions {
        cookies: Some(cookie_parse("base=1")),
        ..options()
    });
    let response = client.get(&format!("{base}/login")).await.unwrap();
    let echo: Value = response.json().unwrap();
    assert_eq!(
        header_of(&echo, "cookie").as_deref(),
        Some("base=1; sid=s1")
    );
    assert_eq!(
        response.cookies().get("sid").map(String::as_str),
        Some("s1")
    );
    // 默认每次请求独立：服务端 Cookie 不带到下一次请求。
    let echo: Value = client.get_json(&format!("{base}/echo")).await.unwrap();
    assert_eq!(header_of(&echo, "cookie").as_deref(), Some("base=1"));
    assert_eq!(client.get_cookies().len(), 1);

    let session = HttpClient::new(ClientOptions {
        persist_cookies: true,
        ..options()
    });
    session.get(&format!("{base}/login")).await.unwrap();
    let echo: Value = session.get_json(&format!("{base}/echo")).await.unwrap();
    assert_eq!(header_of(&echo, "cookie").as_deref(), Some("sid=s1"));
    assert_eq!(
        session.get_cookies().get("sid").map(String::as_str),
        Some("s1")
    );
}

#[tokio::test]
async fn timeouts() {
    let base = app_server().await;
    let client = HttpClient::new(ClientOptions {
        timeout: Some(Duration::from_millis(300)),
        ..options()
    });
    let err = client.get(&format!("{base}/slow")).await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Timeout, "{err:?}");

    let client = HttpClient::new(options());
    let err = client
        .request(
            Method::GET,
            &format!("{base}/slow"),
            RequestOptions {
                timeout: Some(Duration::from_millis(300)),
                ..RequestOptions::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Timeout, "{err:?}");
}

async fn read_head(stream: &mut (impl AsyncReadExt + Unpin)) -> String {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).await.unwrap_or(0) == 0 {
            break;
        }
        buf.push(byte[0]);
    }
    String::from_utf8_lossy(&buf).into_owned()
}

async fn respond(stream: &mut (impl AsyncWriteExt + Unpin), body: &str) {
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// 第一个连接读完请求头后直接断开（模拟复用到已失效的长连接），之后正常应答。
async fn flaky_server() -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let n = seen.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                read_head(&mut stream).await;
                if n > 0 {
                    respond(&mut stream, "ok").await;
                }
            });
        }
    });
    (addr, count)
}

#[tokio::test]
async fn stale_connection_retried_once_for_idempotent_methods() {
    let client = HttpClient::new(options());
    let (addr, count) = flaky_server().await;
    let response = client.get(&format!("http://{addr}/")).await.unwrap();
    assert_eq!(response.bytes(), b"ok");
    assert_eq!(count.load(Ordering::SeqCst), 2);

    let (addr, count) = flaky_server().await;
    let err = client
        .post(&format!("http://{addr}/"), Body::Empty)
        .await
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Protocol, "{err:?}");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn http_proxy_receives_absolute_form() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(String::new()));
    let record = seen.clone();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        *record.lock().unwrap() = read_head(&mut stream).await;
        respond(&mut stream, "via-proxy").await;
    });
    let client = HttpClient::new(ClientOptions {
        proxy: Some(format!(" http://{addr} ")),
        ..options()
    });
    assert_eq!(client.proxy(), Some(format!("http://{addr}").as_str()));
    let response = client.get("http://media.invalid/path?q=1").await.unwrap();
    assert_eq!(response.bytes(), b"via-proxy");
    let head = seen.lock().unwrap().clone();
    assert!(
        head.starts_with("GET http://media.invalid/path?q=1 HTTP/1.1\r\n"),
        "{head}"
    );
}

#[tokio::test]
async fn socks5h_proxy_resolves_remotely() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new((String::new(), 0u16, String::new())));
    let record = seen.clone();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut greeting = [0u8; 2];
        stream.read_exact(&mut greeting).await.unwrap();
        let mut methods = vec![0u8; usize::from(greeting[1])];
        stream.read_exact(&mut methods).await.unwrap();
        stream.write_all(&[5, 0]).await.unwrap();
        let mut request = [0u8; 4];
        stream.read_exact(&mut request).await.unwrap();
        assert_eq!(request[..2], [5, 1], "CONNECT");
        assert_eq!(request[3], 3, "域名由代理解析");
        let len = stream.read_u8().await.unwrap();
        let mut host = vec![0u8; usize::from(len)];
        stream.read_exact(&mut host).await.unwrap();
        let port = stream.read_u16().await.unwrap();
        stream
            .write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0])
            .await
            .unwrap();
        let head = read_head(&mut stream).await;
        *record.lock().unwrap() = (String::from_utf8(host).unwrap(), port, head);
        respond(&mut stream, "via-socks").await;
    });
    let client = HttpClient::new(ClientOptions {
        proxy: Some(format!("socks5h://{addr}")),
        ..options()
    });
    let response = client.get("http://media.invalid:8080/x").await.unwrap();
    assert_eq!(response.bytes(), b"via-socks");
    let (host, port, head) = seen.lock().unwrap().clone();
    assert_eq!((host.as_str(), port), ("media.invalid", 8080));
    assert!(head.starts_with("GET /x HTTP/1.1\r\n"), "{head}");
}

struct TlsServer {
    addr: SocketAddr,
    pem: String,
    connections: Arc<AtomicUsize>,
    versions: Arc<Mutex<Vec<rustls::ProtocolVersion>>>,
}

/// 自签名 HTTPS 服务；`drop_first` 时第一个连接在握手中途断开。
async fn tls_server(drop_first: bool) -> TlsServer {
    let certified = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_owned()]).unwrap();
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(certified.signing_key.serialize_der().into());
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![certified.cert.der().clone()], key)
        .unwrap();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let versions = Arc::new(Mutex::new(Vec::new()));
    let (count, record) = (connections.clone(), versions.clone());
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let n = count.fetch_add(1, Ordering::SeqCst);
            let acceptor = acceptor.clone();
            let record = record.clone();
            tokio::spawn(async move {
                if drop_first && n == 0 {
                    let mut hello = [0u8; 16];
                    let _ = stream.read(&mut hello).await;
                    return;
                }
                let Ok(mut tls) = acceptor.accept(stream).await else {
                    return;
                };
                if let Some(version) = tls.get_ref().1.protocol_version() {
                    record.lock().unwrap().push(version);
                }
                read_head(&mut tls).await;
                respond(&mut tls, "secure").await;
            });
        }
    });
    TlsServer {
        addr,
        pem: certified.cert.pem(),
        connections,
        versions,
    }
}

#[tokio::test]
async fn certificate_verification_modes() {
    let server = tls_server(false).await;
    let url = format!("https://{}/", server.addr);

    let response = HttpClient::new(options()).get(&url).await.unwrap();
    assert_eq!(response.bytes(), b"secure");

    let strict = HttpClient::new(ClientOptions {
        verify: Verify::System,
        ..options()
    });
    let err = strict.get(&url).await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Connect, "{err:?}");

    let dir = std::env::temp_dir().join(format!("mp-http-ca-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let ca = dir.join("ca.pem");
    std::fs::write(&ca, &server.pem).unwrap();
    let pinned = HttpClient::new(ClientOptions {
        verify: Verify::CaFile(ca.clone()),
        ..options()
    });
    assert_eq!(pinned.get(&url).await.unwrap().bytes(), b"secure");
    let missing = HttpClient::new(ClientOptions {
        verify: Verify::CaFile(dir.join("missing.pem")),
        ..options()
    });
    assert!(matches!(
        missing.get(&url).await.unwrap_err(),
        HttpError::InvalidCertificate(_)
    ));
    let _ = std::fs::remove_dir_all(dir);
}

/// HTTP CONNECT 代理：记录每个 CONNECT 目标并转发到本机目标端口。
async fn connect_proxy() -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let targets = Arc::new(Mutex::new(Vec::new()));
    let record = targets.clone();
    tokio::spawn(async move {
        loop {
            let (mut client, _) = listener.accept().await.unwrap();
            let record = record.clone();
            tokio::spawn(async move {
                let head = read_head(&mut client).await;
                let target = head
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_owned();
                record.lock().unwrap().push(target.clone());
                let Ok(mut upstream) = TcpStream::connect(&target).await else {
                    return;
                };
                client
                    .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                    .await
                    .unwrap();
                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            });
        }
    });
    (addr, targets)
}

#[tokio::test]
async fn proxied_https_falls_back_to_tls12_for_idempotent_methods() {
    let server = tls_server(true).await;
    let (proxy, targets) = connect_proxy().await;
    let client = HttpClient::new(ClientOptions {
        proxy: Some(format!("http://{proxy}")),
        ..options()
    });
    let url = format!("https://{}/", server.addr);
    let response = client.get(&url).await.unwrap();
    assert_eq!(response.bytes(), b"secure");
    assert_eq!(server.connections.load(Ordering::SeqCst), 2);
    assert_eq!(
        *server.versions.lock().unwrap(),
        [rustls::ProtocolVersion::TLSv1_2]
    );
    assert_eq!(targets.lock().unwrap().len(), 2);

    // 非幂等方法不重试。
    let server = tls_server(true).await;
    let err = client
        .post(&format!("https://{}/", server.addr), Body::Empty)
        .await
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Connect, "{err:?}");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(server.connections.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn transport_errors_do_not_carry_credentials() {
    // 端口 1 没有服务，连接立即被拒绝。
    let url = "http://someone:hunter2@127.0.0.1:1/3/movie?api_key=topsecret";
    let err = HttpClient::new(options()).get(url).await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Connect, "{err:?}");
    let text = format!("{err} {err:?}");
    assert!(text.contains("127.0.0.1"), "{text}");
    for secret in ["someone", "hunter2", "api_key", "topsecret"] {
        assert!(!text.contains(secret), "{text}");
    }
}
