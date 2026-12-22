//! 网络测试与 Python 真实代码的逐条对拍；有意差异都在 `DIFFERENCES` 一类的常量里列出。

mod common;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{contract, settings, text};
use mp_config::{Environment, NORMAL_USER_AGENT, Settings};
use mp_diagnosis::nettest::catalogue::{Probe, Rule, build_rules, display_address};
use mp_diagnosis::nettest::transport::{HttpReply, HttpRequest, HttpTransport, Route, Transport};
use mp_diagnosis::nettest::{NetworkSettings, NetworkTest, allowed_redirect};
use mp_image::dns::{BoxFuture, Resolver};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// 检查 Python 依赖源与插件市场的目标不移植。
const REMOVED: [&str; 2] = ["pip_proxy", "plugin_market"];
/// Python 允许、本版本拒绝的重定向：实际请求的路径已离开登记范围，端口为 0（Python 当作没有写端口），
/// 带空的账号，或含有控制字符。
const STRICTER_REDIRECTS: [&str; 6] = [
    "https://a.example.test/\tx",
    "https://a.exa\tmple.test/x",
    "https://@a.example.test/x",
    "https://a.example.test:0/x",
    "https://b.example.test/base/../x",
    "https://b.example.test/base/%2e%2e/x",
];

fn configure(case: &Value) -> Settings {
    let base = json!({"TMDB_API_KEY": "synthetic-tmdb-key"});
    let layers = [
        base.as_object().unwrap(),
        case["settings"].as_object().unwrap(),
    ];
    settings(Environment::new(Vec::<(String, String)>::new()), &layers)
}

fn rules(document: &Value, case: &Value) -> Vec<Rule> {
    let enabled: BTreeSet<String> = case["enabled"]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| text(id).to_owned())
        .collect();
    build_rules(&configure(case), text(&document["version"]), &enabled)
}

#[test]
fn catalogue_matches_python() {
    let document = contract("nettest.json");
    for case in document["catalogues"].as_array().unwrap() {
        let got: Vec<Value> = rules(&document, case)
            .iter()
            .map(|rule| {
                let target = rule.target();
                assert_eq!(
                    (target.id, target.name, target.icon),
                    (rule.id, rule.name, rule.icon)
                );
                let (protocol, method, body) = match rule.probe {
                    Probe::Get => ("http", "GET", Value::Null),
                    Probe::Post => ("http", "POST", json!([])),
                    Probe::WebSocket => ("websocket", "GET", Value::Null),
                };
                json!({
                    "id": rule.id, "name": rule.name, "icon": rule.icon, "url": rule.url,
                    "proxy": rule.proxy, "allowed_redirect_prefixes": rule.redirects,
                    "probe_protocol": protocol, "http_method": method, "request_json": body,
                    "module_ids": rule.modules, "success_status_codes": rule.success,
                    "expected_text": rule.expected, "invalid_message": rule.invalid_message,
                    "proxy_name": rule.proxy_name, "headers": rule.headers,
                    "display_address": rule.display, "address": target.address,
                })
            })
            .collect();
        let want: Vec<Value> = case["rules"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|rule| !REMOVED.contains(&text(&rule["id"])))
            .cloned()
            .collect();
        assert_eq!(got, want, "{}", case["name"]);
    }
}

#[test]
fn display_addresses_match_python() {
    for case in contract("nettest.json")["addresses"].as_array().unwrap() {
        assert_eq!(display_address(text(&case[0])), text(&case[1]), "{case}");
    }
}

#[test]
fn redirect_rules_match_python() {
    let document = contract("nettest.json");
    let prefixes: Vec<String> = serde_json::from_value(document["prefixes"].clone()).unwrap();
    for case in document["redirects"].as_array().unwrap() {
        let url = text(&case[0]);
        let python = case[1].as_bool().unwrap();
        let stricter = STRICTER_REDIRECTS.contains(&url);
        assert!(python || !stricter, "只能比 Python 更严：{url}");
        let got = allowed_redirect(url, &prefixes);
        assert_eq!(got.is_some(), python && !stricter, "{url}");
        // 放行的地址，实际请求的主机必须是登记过的主机。
        if let Some(target) = got {
            let host = target.url.host_str().unwrap().to_owned();
            let known = prefixes.iter().any(|prefix| prefix.contains(&host));
            assert!(known && target.url.scheme() == "https", "{url}");
        }
    }
}

type Seen = Arc<Mutex<Vec<(bool, HttpRequest)>>>;

/// 按次序返回样例响应，并记录请求。
struct Scripted {
    replies: Mutex<VecDeque<Value>>,
    seen: Seen,
}

impl Scripted {
    fn next(&self, websocket: bool, request: HttpRequest) -> Value {
        self.seen.lock().unwrap().push((websocket, request));
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("多余的请求")
    }
}

impl Transport for Scripted {
    fn send(&self, request: HttpRequest) -> BoxFuture<'_, Option<HttpReply>> {
        let expected = request.expected.map(|(text, _)| text.to_lowercase());
        let reply = self.next(false, request);
        Box::pin(async move {
            (!reply.is_null()).then(|| HttpReply {
                status: u16::try_from(reply["status"].as_u64().unwrap()).unwrap(),
                location: reply["location"].as_str().map(str::to_owned),
                found: expected.is_some_and(|expected| {
                    text(&reply["text"]).to_lowercase().contains(&expected)
                }),
            })
        })
    }

    fn handshake(&self, request: HttpRequest) -> BoxFuture<'_, bool> {
        let reply = self.next(true, request);
        Box::pin(async move { !reply.is_null() })
    }
}

/// 所有域名都解析到同一个公网地址。
struct Public;

const PUBLIC: IpAddr = IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1));

impl Resolver for Public {
    fn resolve<'a>(&'a self, _host: &'a str) -> BoxFuture<'a, Vec<IpAddr>> {
        Box::pin(async { vec![PUBLIC] })
    }
}

fn normalized(url: &str) -> String {
    let url = url.replacen("wss://", "https://", 1);
    mp_image::url::Target::parse(&url).unwrap().url.to_string()
}

fn compare_request(name: &Value, websocket: bool, got: &HttpRequest, want: &Value) {
    let method = match (websocket, got.post) {
        (true, _) => "WEBSOCKET",
        (_, true) => "POST",
        _ => "GET",
    };
    assert_eq!(method, text(&want["method"]), "{name}");
    assert_eq!(got.url.as_str(), normalized(text(&want["url"])), "{name}");
    assert_eq!(got.timeout, Duration::from_secs(10), "{name}");
    match (&got.route, want["proxy"]["https"].as_str()) {
        (Route::Proxy(proxy), Some(want)) => assert_eq!(proxy.as_str(), want, "{name}"),
        (Route::Direct(addresses), None) => assert_eq!(addresses, &[PUBLIC], "{name}"),
        _ => panic!("{name} 的线路不同"),
    }
    let mut headers: BTreeMap<String, String> = got.headers.iter().cloned().collect();
    if let Some(want) = want["headers"].as_object() {
        let mut want: BTreeMap<String, String> = want
            .iter()
            .map(|(name, value)| (name.clone(), text(value).to_owned()))
            .collect();
        // GitHub 令牌不发给第三方加速代理。
        if got.url.host_str() == Some("gh.example.test") {
            assert!(!headers.contains_key("Authorization"), "{name}");
            want.remove("Authorization");
        }
        assert_eq!(headers, want, "{name}");
    } else {
        // 没有专用请求头时，Python 的客户端加上浏览器标识与正文类型，见 `wire`。
        assert_eq!(want["user_agent"], NORMAL_USER_AGENT);
        let agent = headers.remove("User-Agent");
        assert_eq!(agent.as_deref(), Some(NORMAL_USER_AGENT));
    }
}

#[tokio::test]
async fn runs_match_python() {
    let document = contract("nettest.json");
    for case in document["runs"].as_array().unwrap() {
        let name = &case["name"];
        let seen = Seen::default();
        let transport = Scripted {
            replies: Mutex::new(case["replies"].as_array().unwrap().clone().into()),
            seen: Arc::clone(&seen),
        };
        let network = NetworkSettings::from_settings(&configure(case));
        let outcome = NetworkTest::new(Arc::new(transport), Arc::new(Public))
            .execute(
                &rules(&document, case),
                &network,
                case["id"].as_str(),
                case["url"].as_str(),
            )
            .await;
        let got = json!({
            "success": outcome.success,
            "message": outcome.message,
            "timed": outcome.elapsed.is_some(),
        });
        assert_eq!(got, case["result"], "{name}");
        let seen = seen.lock().unwrap();
        let want = case["requests"].as_array().unwrap();
        assert_eq!(seen.len(), want.len(), "{name}");
        for ((websocket, got), want) in seen.iter().zip(want) {
            compare_request(name, *websocket, got, want);
        }
    }
}

/// 实际发出的请求头与正文。
#[tokio::test]
async fn wire_requests_match_python() {
    let document = contract("nettest.json");
    for case in document["wire"].as_array().unwrap() {
        let method = text(&case["method"]);
        // 取规则没有专用请求头时程序给出的请求头。
        let plain = {
            let seen = Seen::default();
            let transport = Scripted {
                replies: Mutex::new(VecDeque::from([Value::Null])),
                seen: Arc::clone(&seen),
            };
            let first = document["runs"][0].clone();
            let test = NetworkTest::new(Arc::new(transport), Arc::new(Public));
            let network = NetworkSettings::default();
            let rules = rules(&document, &first);
            test.execute(&rules, &network, Some("tmdb_api"), None).await;
            seen.lock().unwrap()[0].1.headers.clone()
        };
        let headers = case["headers"].as_object().map_or(plain, |headers| {
            let pairs = headers.iter();
            pairs
                .map(|(name, value)| (name.clone(), text(value).to_owned()))
                .collect()
        });
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = server.local_addr().unwrap().port();
        let request = HttpRequest {
            post: method == "POST",
            url: format!("http://127.0.0.1:{port}/x").parse().unwrap(),
            route: Route::Direct(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]),
            headers,
            expected: None,
            timeout: Duration::from_secs(20),
        };
        let received = tokio::spawn(async move {
            let (mut stream, _) = server.accept().await.unwrap();
            let mut data = Vec::new();
            while !complete(&data) {
                assert!(stream.read_buf(&mut data).await.unwrap() > 0);
            }
            let reply = b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
            stream.write_all(reply).await.unwrap();
            String::from_utf8(data).unwrap()
        });
        let transport = HttpTransport::default();
        if method == "WEBSOCKET" {
            assert!(!transport.handshake(request).await, "没有升级");
        } else {
            assert_eq!(transport.send(request).await.unwrap().status, 200);
        }
        let raw = received
            .await
            .unwrap()
            .replace(&format!(":{port}"), ":{port}");
        let (head, body) = raw.split_once("\r\n\r\n").unwrap();
        let (line, fields) = head.split_once("\r\n").unwrap();
        let mut sent: Map<String, Value> = fields
            .split("\r\n")
            .map(|field| field.split_once(": ").unwrap())
            .map(|(name, value)| (name.to_lowercase(), value.into()))
            .collect();
        let mut want = case["sent"].as_object().unwrap().clone();
        assert_eq!((line, body), (text(&case["line"]), text(&case["body"])));
        // 由连接层决定的请求头：HTTP/1.1 默认保持连接；压缩方式按本程序支持的写。
        for name in ["connection", "accept-encoding"] {
            if method != "WEBSOCKET" {
                sent.remove(name);
                want.remove(name);
            }
        }
        if method == "WEBSOCKET" {
            assert!(sent.remove("sec-websocket-key").is_some());
            for name in ["accept", "accept-encoding", "content-type"] {
                sent.remove(name);
            }
        }
        assert_eq!(Value::from(sent), Value::from(want), "{method}");
    }
}

/// 请求头与 `Content-Length` 指明的正文都已收到。
fn complete(data: &[u8]) -> bool {
    let Ok(raw) = std::str::from_utf8(data) else {
        return false;
    };
    let Some((head, body)) = raw.split_once("\r\n\r\n") else {
        return false;
    };
    let head = head.to_lowercase();
    let length = head.split("content-length: ").nth(1);
    let length = length.and_then(|rest| rest.lines().next()?.parse().ok());
    body.len() >= length.unwrap_or(0)
}
