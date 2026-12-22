//! 接口文档的契约测试（工单 #96），不需要数据库：
//!
//! - 编进程序的文档与路由登记表、`contracts/api_docs/document.json` 一致（`MOVIEPILOT_UPDATE_COVERAGE=1` 时重写，
//!   见 `scripts/update_api_docs.sh`）；
//! - 实际返回的文档只列已实现的接口，每个接口的描述与 Python 相同，没有悬空或多余的引用，不带导出信息；
//! - 四个文档路由按 `contracts/api_docs/pages.json` 逐条回放：开关、响应头、正文、405 与结尾斜杠。

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock, RwLock};

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode};
use http_body_util::BodyExt;
use mp_api::api_docs::{PREFIX_MARK, TITLE_MARK};
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_config::{Environment, Settings};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

const PACKED: &str = "crates/mp-api/src/api_docs/openapi.gz";
const OUTDATED: &str =
    "接口文档与路由登记表不一致：运行 scripts/update_api_docs.sh 重新生成并提交改动的文件";
const SCHEMAS: &str = "#/components/schemas/";

fn repo_file(path: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(path)
}

fn load_json(path: &str) -> Value {
    serde_json::from_str(&std::fs::read_to_string(repo_file(path)).unwrap()).unwrap()
}

/// Python 版的完整文档。
fn python_document() -> &'static Value {
    static DOCUMENT: OnceLock<Value> = OnceLock::new();
    DOCUMENT.get_or_init(|| {
        let mut contract = load_json("contracts/api_docs/document.json");
        let document = contract["document"].take();
        let mut digest = String::new();
        for byte in Sha256::digest(document.to_string()) {
            write!(digest, "{byte:02x}").unwrap();
        }
        assert_eq!(
            contract["meta"]["sha256"], digest,
            "文档的 JSON 写法与 Python 不同"
        );
        document
    })
}

/// 登记表里的接口（方法与完整路径），不含 Python 不写进文档的兼容入口与文档接口自身。
fn listed_operations() -> BTreeSet<(String, String)> {
    let routes = load_json("contracts/openapi/routes.json");
    let hidden: BTreeSet<(&str, &str)> = routes["routes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|route| route["in_openapi"] == false)
        .map(|route| {
            (
                route["method"].as_str().unwrap(),
                route["path"].as_str().unwrap(),
            )
        })
        .collect();
    mp_api::routes::specs()
        .iter()
        .map(|spec| (spec.method.to_string(), spec.full_path("/api/v1")))
        .filter(|(method, path)| !hidden.contains(&(method.as_str(), path.as_str())))
        // 可含斜杠的路径参数在文档里不带 `:path`。
        .map(|(method, path)| (method, path.replace(":path}", "}")))
        .collect()
}

/// 文档里的接口。
fn documented_operations(document: &Value) -> BTreeSet<(String, String)> {
    document["paths"]
        .as_object()
        .unwrap()
        .iter()
        .flat_map(|(path, operations)| {
            operations
                .as_object()
                .unwrap()
                .keys()
                .map(move |method| (method.to_uppercase(), path.clone()))
        })
        .collect()
}

/// 直接引用的模型名。
fn references(value: &Value, found: &mut Vec<String>) {
    match value {
        Value::String(text) => {
            found.extend(text.strip_prefix(SCHEMAS).map(str::to_owned));
        }
        Value::Array(items) => items.iter().for_each(|item| references(item, found)),
        Value::Object(fields) => fields.values().for_each(|item| references(item, found)),
        _ => {}
    }
}

/// 从接口出发能到达的模型。
fn reachable(document: &Value) -> BTreeSet<String> {
    let mut pending = Vec::new();
    references(&document["paths"], &mut pending);
    let mut found = BTreeSet::new();
    while let Some(name) = pending.pop() {
        if found.insert(name.clone()) {
            references(&document["components"]["schemas"][&name], &mut pending);
        }
    }
    found
}

/// 接口用到的安全方案。
fn security_schemes(document: &Value) -> BTreeSet<String> {
    let operations = document["paths"].as_object().unwrap().values();
    operations
        .flat_map(|operations| operations.as_object().unwrap().values())
        .filter_map(|operation| operation["security"].as_array())
        .flatten()
        .flat_map(|requirement| requirement.as_object().unwrap().keys().cloned())
        .collect()
}

/// 编进程序的内容：去掉没有实现的接口、不再引用的模型与安全方案，前缀和项目名换成占位字节。
fn packed_document() -> Vec<u8> {
    let mut document = python_document().clone();
    let listed = listed_operations();
    let paths = document["paths"].as_object_mut().unwrap();
    for (path, operations) in paths.iter_mut() {
        operations
            .as_object_mut()
            .unwrap()
            .retain(|method, _| listed.contains(&(method.to_uppercase(), path.clone())));
    }
    paths.retain(|_, operations| !operations.as_object().unwrap().is_empty());
    let documented = documented_operations(&document);
    let missing: Vec<_> = listed.difference(&documented).collect();
    assert!(missing.is_empty(), "Python 文档里没有这些接口：{missing:?}");

    let models = reachable(&document);
    let schemes = security_schemes(&document);
    let components = document["components"].as_object_mut().unwrap();
    for (section, used) in [("schemas", models), ("securitySchemes", schemes)] {
        let entries = components[section].as_object_mut().unwrap();
        entries.retain(|name, _| used.contains(name));
        assert_eq!(entries.len(), used.len(), "{section} 有悬空引用");
    }

    // 占位先写成控制字符，序列化后是六个字符的转义写法，再换成单个字节。
    let (prefix, title) = (char::from(PREFIX_MARK), char::from(TITLE_MARK));
    let marked = |text: &str| text.replacen("/api/v1", &prefix.to_string(), 1);
    let paths = document["paths"].as_object_mut().unwrap();
    *paths = std::mem::take(paths)
        .into_iter()
        .map(|(path, operations)| (marked(&path), operations))
        .collect::<Map<_, _>>();
    document["info"]["title"] = json!(title.to_string());
    let schemes = &mut document["components"]["securitySchemes"];
    let token = &mut schemes["OAuth2PasswordBearer"]["flows"]["password"]["tokenUrl"];
    *token = json!(marked(token.as_str().unwrap()));
    // 资源令牌的 Cookie 以项目名命名。
    assert_eq!(schemes["resource_token_cookie"]["name"], "MoviePilot");
    schemes["resource_token_cookie"]["name"] = json!(title.to_string());
    let text = document.to_string();
    assert!(!text.bytes().any(|byte| byte.is_ascii_control()));
    text.replace("\\u0001", &prefix.to_string())
        .replace("\\u0002", &title.to_string())
        .into_bytes()
}

#[test]
fn openapi_file_is_current() {
    let expected = packed_document();
    let path = repo_file(PACKED);
    let unpack = || {
        let mut content = Vec::new();
        let file = std::fs::read(&path).unwrap_or_default();
        flate2::read::GzDecoder::new(file.as_slice())
            .read_to_end(&mut content)
            .map(|_| content)
            .unwrap_or_default()
    };
    if std::env::var_os("MOVIEPILOT_UPDATE_COVERAGE").is_some() && unpack() != expected {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        encoder.write_all(&expected).unwrap();
        std::fs::write(&path, encoder.finish().unwrap()).unwrap();
    }
    assert!(unpack() == expected, "{OUTDATED}");
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

/// 只有认证服务的应用；连接池不会真的连接。
fn application(prefix: &str) -> (Router, Arc<AuthService>) {
    let root = std::env::temp_dir().display().to_string();
    let env = Environment::new([
        ("CONFIG_DIR".to_owned(), root.clone()),
        ("MOVIEPILOT_SECRETS_DIR".to_owned(), "false".to_owned()),
        ("HOME".to_owned(), root),
    ]);
    let settings = Settings::load_with(env, Vec::new()).unwrap();
    let pool = sqlx::PgPool::connect_lazy("postgresql://nobody@127.0.0.1:1/none").unwrap();
    let service = Arc::new(AuthService::new(pool, Arc::new(RwLock::new(settings))));
    let state = AppState::new(Arc::new(Health::default()), prefix);
    state.set_auth(Arc::clone(&service));
    (mp_api::router(state), service)
}

async fn send(app: &Router, method: &str, path: &str) -> Reply {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "testserver")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    Reply {
        status: parts.status,
        headers: parts.headers,
        body: body.collect().await.unwrap().to_bytes().to_vec(),
    }
}

fn configure(service: &AuthService, enabled: bool, title: &str) {
    let mut settings = service.settings_handle().write().unwrap();
    let mut values = settings.values().clone();
    values.api_docs_enable = enabled;
    title.clone_into(&mut values.project_name);
    *settings = Settings::from_values(settings.environment().clone(), values);
}

/// 开放时实际返回的文档。
async fn served(prefix: &str, title: &str) -> Value {
    let (app, service) = application(prefix);
    configure(&service, true, title);
    let reply = send(&app, "GET", &format!("{prefix}/openapi.json")).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        reply.headers["content-length"],
        reply.body.len().to_string()
    );
    serde_json::from_slice(&reply.body).unwrap()
}

#[tokio::test]
async fn document_lists_exactly_the_implemented_operations() {
    let document = served("/api/v1", "MoviePilot").await;
    let python = python_document();
    let listed = listed_operations();
    let documented = documented_operations(&document);
    let extra: Vec<_> = documented.difference(&listed).collect();
    let missing: Vec<_> = listed.difference(&documented).collect();
    assert!(
        extra.is_empty() && missing.is_empty(),
        "{OUTDATED}\n没有实现却列出：{extra:?}\n已经实现却漏掉：{missing:?}"
    );

    // 每个接口、模型与安全方案的描述和 Python 相同，次序也相同。
    assert_eq!(document["openapi"], python["openapi"]);
    assert_eq!(document["info"], python["info"]);
    let sections: Vec<&String> = document.as_object().unwrap().keys().collect();
    let expected: Vec<&String> = python.as_object().unwrap().keys().collect();
    assert_eq!(sections, expected, "顶层不能有导出信息");
    for (path, operations) in document["paths"].as_object().unwrap() {
        for (method, operation) in operations.as_object().unwrap() {
            assert_eq!(
                operation.to_string(),
                python["paths"][path][method].to_string(),
                "{method} {path}"
            );
        }
    }
    for section in ["schemas", "securitySchemes"] {
        for (name, value) in document["components"][section].as_object().unwrap() {
            assert_eq!(
                value.to_string(),
                python["components"][section][name].to_string(),
                "{section}.{name}"
            );
        }
    }
    let order = |document: &Value, section: &Value| -> Vec<String> {
        let kept = document.as_object().unwrap();
        let all = section.as_object().unwrap().keys();
        all.filter(|name| kept.contains_key(*name))
            .cloned()
            .collect()
    };
    for pointer in ["/paths", "/components/schemas"] {
        let ours = document.pointer(pointer).unwrap();
        let theirs = python.pointer(pointer).unwrap();
        let names: Vec<String> = ours.as_object().unwrap().keys().cloned().collect();
        assert_eq!(names, order(ours, theirs), "{pointer} 的次序");
    }

    // 引用都有定义，定义都被引用。
    let schemas: BTreeSet<String> = document["components"]["schemas"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    assert_eq!(schemas, reachable(&document));
}

/// 快照里的导出信息、隐藏标记和机器信息不能出现在返回的文档里。
#[tokio::test]
async fn document_carries_no_export_details() {
    let text = served("/api/v1", "MoviePilot").await.to_string();
    let meta = load_json("contracts/api_docs/document.json")["meta"].take();
    for forbidden in [
        "x-moviepilot-export",
        "x-moviepilot-hidden-from-schema",
        "export_api_docs_contract",
        "openapi_snapshot",
        "gil_disabled",
        "/tmp/",
        "/home/",
        "testserver",
        meta["git"]["sha"].as_str().unwrap(),
    ] {
        assert!(!text.contains(forbidden), "文档里出现 {forbidden}");
    }
}

#[tokio::test]
async fn prefix_and_title_follow_the_configuration() {
    let title = "媒体\"库\\</script>";
    let document = served("/backend", title).await;
    assert_eq!(document["info"]["title"], title);
    let schemes = &document["components"]["securitySchemes"];
    assert_eq!(
        schemes["OAuth2PasswordBearer"]["flows"]["password"]["tokenUrl"],
        "/backend/login/access-token"
    );
    assert_eq!(schemes["resource_token_cookie"]["name"], title);
    let paths: BTreeSet<(String, String)> = documented_operations(&document);
    let expected: BTreeSet<(String, String)> = listed_operations()
        .into_iter()
        .map(|(method, path)| (method, path.replacen("/api/v1", "/backend", 1)))
        .collect();
    assert_eq!(paths, expected);

    let (app, service) = application("/backend");
    configure(&service, true, title);
    for path in ["/docs", "/redoc"] {
        let page = String::from_utf8(send(&app, "GET", path).await.body).unwrap();
        assert!(page.contains("/backend/openapi.json"), "{path}");
        assert!(!page.contains("/api/v1"), "{path}");
    }
    assert_eq!(
        send(&app, "GET", "/api/v1/openapi.json").await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn document_routes_replay_the_contract() {
    let contract = load_json("contracts/api_docs/pages.json");
    let mut checked = 0;
    for scenario in contract["scenarios"].as_array().unwrap() {
        let (app, service) = application("/api/v1");
        let title = scenario["title"].as_str().unwrap();
        let markup = title.contains('<');
        for step in scenario["steps"].as_array().unwrap() {
            configure(&service, step["enabled"].as_bool().unwrap(), title);
            for exchange in step["exchanges"].as_array().unwrap() {
                let method = exchange["method"].as_str().unwrap();
                let path = exchange["path"].as_str().unwrap();
                let id = format!("{} {method} {path}", scenario["name"]);
                let reply = send(&app, method, path).await;
                assert_eq!(reply.status.as_u16(), exchange["status"], "{id}");
                let headers = exchange["headers"].as_object().unwrap();
                for (name, value) in headers {
                    let actual = reply.headers.get(name).map(|v| v.to_str().unwrap());
                    // 307 没有正文，长度头由连接层补上；转义后的页面长度不同。
                    let skipped = name == "content-length" && (reply.body.is_empty() || markup);
                    if !skipped {
                        assert_eq!(actual, value.as_str(), "{id} {name}");
                    }
                }
                for name in reply.headers.keys() {
                    let ours = name == "content-length";
                    assert!(ours || headers.contains_key(name.as_str()), "{id} {name}");
                }
                if let Some(info) = exchange.get("info") {
                    let document: Value = serde_json::from_slice(&reply.body).unwrap();
                    assert_eq!(&document["info"], info, "{id}");
                    assert_eq!(document["openapi"], exchange["openapi"], "{id}");
                } else {
                    let mut expected = exchange["body"].as_str().unwrap().to_owned();
                    if markup {
                        // 有意差异：Python 原样拼接项目名，这里转义。
                        let escaped =
                            "&lt;/title&gt;&lt;script&gt;alert(1)&lt;/script&gt;&amp;&quot;&#x27;";
                        assert!(!expected.contains(escaped));
                        expected = expected.replace(title, escaped);
                    }
                    assert_eq!(String::from_utf8(reply.body).unwrap(), expected, "{id}");
                }
                checked += 1;
            }
        }
    }
    assert!(checked >= 60, "只核对了 {checked} 条");
}
