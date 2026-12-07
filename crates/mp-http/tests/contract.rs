//! 与 Python `RequestUtils` 导出的夹具（`contracts/http/units.json`）比对。

use std::path::PathBuf;
use std::time::Duration;

use mp_http::decode::{
    decode_html, decode_xml, detect_html_encoding, detect_xml_declared_encoding,
};
use mp_http::{
    ClientOptions, DetectMode, ProxyInput, Verify, convert_proxies, cookie_header, cookie_parse,
};
use serde_json::Value;

fn units() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/http/units.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn opt_str(v: &Value) -> Option<String> {
    v.as_str().map(str::to_owned)
}

#[test]
fn cookie_parse_matches_python() {
    for case in units()["cookie_parse"].as_array().unwrap() {
        let input = case["input"].as_str().unwrap();
        let parsed = cookie_parse(input);
        let expected: Vec<(String, String)> = case["dict"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| {
                (
                    p[0].as_str().unwrap().to_owned(),
                    p[1].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        let got: Vec<(String, String)> = parsed.clone().into_iter().collect();
        assert_eq!(got, expected, "cookie_parse({input:?})");
        assert_eq!(
            cookie_parse(&cookie_header(&parsed)),
            parsed,
            "{input:?} 往返"
        );
    }
}

#[test]
fn proxy_conversion_matches_python() {
    for case in units()["proxy_conversion"].as_array().unwrap() {
        let input = &case["input"];
        let expected = opt_str(&case["proxy"]);
        let got = match input {
            Value::Null => None,
            Value::String(s) => convert_proxies(ProxyInput::Url(s)),
            Value::Object(map) => convert_proxies(ProxyInput::Map {
                http: map.get("http").and_then(Value::as_str),
                https: map.get("https").and_then(Value::as_str),
            }),
            other => panic!("未知输入 {other}"),
        };
        assert_eq!(got, expected, "{input}");
    }
}

#[test]
fn default_headers_match_python() {
    for case in units()["default_headers"].as_array().unwrap() {
        let input = &case["input"];
        let text = |k: &str| opt_str(&input[k]);
        let options = ClientOptions {
            headers: input["headers"]
                .as_object()
                .map(|map| map.iter().map(|(k, v)| (k.clone(), opt_str(v))).collect()),
            ua: text("ua"),
            referer: text("referer"),
            content_type: text("content_type"),
            accept_type: text("accept_type"),
            ..ClientOptions::default()
        };
        let expected: Vec<(String, String)> = case["headers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| {
                (
                    p[0].as_str().unwrap().to_owned(),
                    p[1].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        assert_eq!(options.default_headers(), expected, "{input}");
        assert_eq!(
            mp_http::DEFAULT_TIMEOUT,
            Duration::from_secs(case["timeout"].as_u64().unwrap())
        );
        assert_eq!(
            options.verify == Verify::Disabled,
            !case["verify"].as_bool().unwrap()
        );
        assert_eq!(
            options.follow_redirects,
            case["follow_redirects"].as_bool().unwrap()
        );
        assert_eq!(options.http2, case["http2"].as_bool().unwrap());
        assert_eq!(options.trust_env, case["trust_env"].as_bool().unwrap());
    }
}

#[test]
fn constants_match_python() {
    let doc = units();
    let methods: Vec<&str> = mp_http::IDEMPOTENT_METHODS
        .iter()
        .map(mp_http::Method::as_str)
        .collect();
    let expected: Vec<&str> = doc["retry_idempotent_methods"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m.as_str().unwrap())
        .collect();
    assert_eq!(methods, expected);
    assert_eq!(
        mp_http::H2_PROXY_BREAKER_COOLDOWN,
        Duration::from_secs(doc["h2_proxy_breaker_cooldown"].as_u64().unwrap())
    );
    let pool = &doc["pool"];
    assert_eq!(
        pool["max_keepalive_connections"],
        mp_http::MAX_KEEPALIVE_CONNECTIONS
    );
    assert_eq!(
        mp_http::KEEPALIVE_EXPIRY,
        Duration::from_secs(pool["keepalive_expiry"].as_u64().unwrap())
    );
    assert_eq!(
        pool["max_shared_transports_per_loop"],
        mp_http::MAX_SHARED_TRANSPORTS
    );
    assert_eq!(doc["correlation_header"], mp_http::CORRELATION_ID_HEADER);
}

#[test]
fn xml_declared_encoding_matches_python() {
    for case in units()["xml_declared_encoding"].as_array().unwrap() {
        // 夹具的输入是 latin-1 解码后的字符串，还原成原始字节。
        let input: Vec<u8> = case["input"]
            .as_str()
            .unwrap()
            .chars()
            .map(|c| u8::try_from(u32::from(c)).unwrap())
            .collect();
        assert_eq!(
            detect_xml_declared_encoding(&input),
            opt_str(&case["encoding"]),
            "{}",
            case["input"]
        );
    }
}

#[test]
fn html_decode_matches_python() {
    for case in units()["html_decode"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let mode = DetectMode::from_performance_flag(case["performance_mode"].as_bool().unwrap());
        let content = hex(case["content_hex"].as_str().unwrap());
        let content_type = case["content_type"].as_str();
        assert_eq!(
            decode_html(&content, content_type, mode),
            case["decoded"].as_str().unwrap(),
            "{id} {mode:?}"
        );
        // UTF-8 判定（含是否去 BOM）与 Python 相同；其余编码名因探测器不同只比对解码结果。
        // 兼容模式下 chardet 置信度低于 0.8（`ENCODING_DETECTION_MIN_CONFIDENCE`）时 Python 会继续看
        // BOM/正文/响应头，而 chardetng 没有置信度、总是采信探测结果：判定可能不同，解码结果仍一致。
        let low_confidence = case["chardet"]["confidence"].as_f64().unwrap() < 0.8;
        if mode == DetectMode::Compatible && low_confidence {
            continue;
        }
        let detected = detect_html_encoding(&content, content_type, mode);
        match case["detected"].as_str().unwrap() {
            "utf-8" => assert!(
                detected.encoding == encoding_rs::UTF_8 && !detected.strip_bom,
                "{id} {mode:?}"
            ),
            "UTF-8-SIG" => assert!(detected.strip_bom, "{id} {mode:?}"),
            // 纯 ASCII：chardet 报 ascii，chardetng 报 UTF-8 一类 ASCII 兼容编码，解码等价。
            "ascii" => assert!(detected.encoding.is_ascii_compatible(), "{id} {mode:?}"),
            _ => assert!(detected.encoding != encoding_rs::UTF_8, "{id} {mode:?}"),
        }
    }
}

#[test]
fn xml_decode_matches_python() {
    for case in units()["xml_decode"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let mode = DetectMode::from_performance_flag(case["performance_mode"].as_bool().unwrap());
        let content = hex(case["content_hex"].as_str().unwrap());
        assert_eq!(
            mp_http::decode::requests_encoding(case["content_type"].as_str()),
            opt_str(&case["response_encoding"]),
            "{id}"
        );
        assert_eq!(
            decode_xml(&content, case["response_encoding"].as_str(), mode),
            case["decoded"].as_str().unwrap(),
            "{id} {mode:?}"
        );
    }
}
