//! 工单 #77 的共享关系与身份转换契约回放。
//!
//! - `contracts/media_api/convert.json`：豆瓣、`IMDb` 等来源到 TMDB 的转换与按需匹配，数据源走本地 mock 代理，
//!   共享关系端口是按表应答的替身；比较转换结果、端口调用、发出的请求与被隔离的模块异常；
//! - `contracts/media_api/client.json`：共享关系客户端对本机服务的收发、缓存、冷却、超时与开关，时钟按脚本推进。

#[path = "support/chain.rs"]
mod chain_support;
#[path = "support/mapping.rs"]
mod mapping_support;
mod support;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chain_support::{ChainEnv, ModuleErrors, load_settings};
use mapping_support::{MappingServer, TablePort, query};
use mp_meta::{MediaType, ParseOptions};
use mp_recognize::IdentityConverter;
use mp_recognize::mapping::client::{
    CACHE_LIMIT, FAILURE_TTL, INFLIGHT_LIMIT, MappingConfig, MediaMappingClient, NEGATIVE_TTL,
    POSITIVE_TTL, QUERY_TIMEOUT, REPORT_TIMEOUT,
};
use mp_recognize::mapping::tasks::BackgroundTasks;
use mp_recognize::mapping::{MediaMapping, MediaMappingPort};
use serde_json::{Map, Value, json};
use support::MockProxy;

fn contract(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(format!("../../contracts/media_api/{name}.json"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn list(value: &Value) -> &[Value] {
    value.as_array().unwrap()
}

/// 临时目录（删除时清理）。
struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "mp-recognize-{label}-p{}n{number}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 数值按大小比较（`1` 与 `1.0` 不同），其余相等。
fn same(expected: &Value, actual: &Value) -> bool {
    match (expected, actual) {
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len() && a.iter().all(|(k, v)| b.get(k).is_some_and(|w| same(v, w)))
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(v, w)| same(v, w))
        }
        (Value::Number(a), Value::Number(b)) => {
            a.is_f64() == b.is_f64() && a.as_f64() == b.as_f64()
        }
        _ => expected == actual,
    }
}

fn brief(value: &Value) -> String {
    value.to_string().chars().take(1500).collect()
}

/// 逐项比较一次转换调用。
fn compare_call(failures: &mut Vec<String>, name: &str, call: &Value, actual: &[(&str, Value)]) {
    for (field, actual) in actual {
        let expected = &call[*field];
        if !same(expected, actual) {
            failures.push(format!(
                "{name} {} {}:{} {} S{} {field}\n  期望 {}\n  实际 {}",
                call["op"],
                call["media_source"],
                call["media_id"],
                call["type"],
                call["season"],
                brief(expected),
                brief(actual)
            ));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conversion_matches_python_contract() {
    let contract = contract("convert");
    let environment = &contract["environment"];
    let materials: Map<String, Value> = contract["materials"]
        .as_object()
        .unwrap()
        .iter()
        .flat_map(|(group, items)| {
            items
                .as_object()
                .unwrap()
                .iter()
                .map(move |(name, body)| (format!("{group}/{name}"), body.clone()))
        })
        .collect();
    let proxy = MockProxy::start(materials).await;
    let root = TempDir::new("convert");
    let fake_key = environment["fake_key"].as_str().unwrap();
    let mut failures = Vec::new();
    let mut calls = 0;
    for scenario in list(&contract["scenarios"]) {
        let name = scenario["name"].as_str().unwrap();
        let settings = load_settings(
            &root.0.join(name),
            environment["baseline"].as_object().unwrap(),
            fake_key,
            &proxy.url(),
        );
        let parts = ChainEnv {
            proxy: &proxy,
            fake_key,
            fake_key2: environment["fake_key2"].as_str().unwrap(),
            load_ts: environment["load_ts"].as_str().unwrap(),
            call_ts: environment["call_ts"].as_str().unwrap(),
            user_agent: "test",
            user_uid: "test",
        }
        .build(&settings, &ParseOptions::default_shared());
        let errors = Arc::new(ModuleErrors::default());
        let chain = Arc::new(parts.chain.with_hooks(errors.clone()));
        let port =
            (!scenario["mappings"].is_null()).then(|| TablePort::new(scenario["mappings"].clone()));
        let converter = IdentityConverter::new(
            chain,
            port.clone().map(|port| port as Arc<dyn MediaMappingPort>),
        );
        proxy.configure(list(&scenario["routes"]), None);
        let mut seen = 0;
        for call in list(&scenario["calls"]) {
            calls += 1;
            let result = if call["op"] == "match" {
                let found = converter.match_mapping(&query(call)).await;
                found.map(|mapping| mapping.to_value())
            } else {
                converter
                    .convert_to_tmdb(
                        call["media_source"].as_str().unwrap(),
                        call["media_id"].as_str().unwrap(),
                        call["type"].as_str().and_then(MediaType::from_zh),
                        call["season"].as_i64(),
                    )
                    .await
                    .map(Value::Object)
            }
            .unwrap_or(Value::Null);
            let (log, unmatched) = proxy.take();
            assert!(unmatched.is_empty(), "{name}：{unmatched:?}");
            let mut requests = support::briefs(&log[seen..]);
            seen = log.len();
            support::sort_briefs(&mut requests);
            let mut expected = list(&call["requests"]).to_vec();
            support::sort_briefs(&mut expected);
            let actual = [
                ("result", result),
                ("requests", Value::Array(requests)),
                (
                    "port",
                    Value::Array(port.as_ref().map(|port| port.take()).unwrap_or_default()),
                ),
                ("module_errors", Value::Array(errors.take())),
            ];
            let mut call = call.clone();
            call["requests"] = Value::Array(expected);
            compare_call(&mut failures, name, &call, &actual);
        }
    }
    assert!(
        failures.is_empty(),
        "{} 处与 Python 契约不一致：\n{}",
        failures.len(),
        failures.join("\n")
    );
    assert_eq!(json!(calls), contract["meta"]["calls"]);
}

#[test]
fn client_constants_match() {
    let contract = contract("client");
    let constants = &contract["constants"];
    for (name, actual) in [
        ("query_timeout", QUERY_TIMEOUT.as_secs_f64()),
        ("report_timeout", REPORT_TIMEOUT.as_secs_f64()),
        ("positive_ttl", POSITIVE_TTL.as_secs_f64()),
        ("negative_ttl", NEGATIVE_TTL.as_secs_f64()),
        ("failure_ttl", FAILURE_TTL.as_secs_f64()),
    ] {
        assert_eq!(constants[name].as_f64(), Some(actual), "{name}");
    }
    assert_eq!(constants["cache_limit"], json!(CACHE_LIMIT));
    assert_eq!(constants["inflight_limit"], json!(INFLIGHT_LIMIT));
}

/// 只留下本次步骤之前就存在的任务（监听循环）：上报与连接处理都已结束。
async fn settle(baseline: usize) {
    let metrics = tokio::runtime::Handle::current().metrics();
    while metrics.num_alive_tasks() > baseline {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// 单线程运行时才能推进时钟；真实收发期间时钟照常走，推进只发生在两步之间。
#[tokio::test]
async fn client_matches_python_contract() {
    let contract = contract("client");
    let server = MappingServer::start().await;
    let baseline = tokio::runtime::Handle::current()
        .metrics()
        .num_alive_tasks();
    let mut failures = Vec::new();
    let mut steps = 0;
    for scenario in list(&contract["scenarios"]) {
        let name = scenario["name"].as_str().unwrap();
        server.configure(list(&scenario["replies"]).to_vec());
        let config = Arc::new(Mutex::new(MappingConfig {
            server_host: server.url.clone(),
            enabled: true,
            proxy: None,
        }));
        let source = Arc::clone(&config);
        let client = MediaMappingClient::new(
            Arc::new(move || source.lock().unwrap().clone()),
            BackgroundTasks::default(),
        );
        for (index, step) in list(&scenario["steps"]).iter().enumerate() {
            steps += 1;
            let mut result = Value::Null;
            match step["op"].as_str().unwrap() {
                "advance" => {
                    tokio::time::pause();
                    let seconds = step["seconds"].as_f64().unwrap();
                    tokio::time::advance(Duration::from_secs_f64(seconds)).await;
                    tokio::time::resume();
                }
                "configure" => {
                    let mut config = config.lock().unwrap();
                    let settings = &step["settings"];
                    if let Some(host) = settings.get("host").and_then(Value::as_str) {
                        config.server_host = host.replace("{server}", &server.url);
                    }
                    if let Some(enabled) = settings.get("MEDIA_RECOGNIZE_SHARE") {
                        config.enabled = enabled.as_bool().unwrap();
                    }
                }
                "query" => {
                    let found = client.query(&query(&step["query"])).await;
                    result = found.map_or(Value::Null, |mapping| mapping.to_value());
                }
                _ => client.share(MediaMapping::from_value(&step["mapping"]).unwrap()),
            }
            settle(baseline).await;
            // httpx 缺省的 User-Agent 在 Rust 侧对应不发送该头。
            let expected: Vec<Value> = list(&step["requests"])
                .iter()
                .cloned()
                .map(|mut request| {
                    let headers = request["headers"].as_object_mut().unwrap();
                    if headers.get("user-agent") == Some(&json!("<httpx-default>")) {
                        headers.shift_remove("user-agent");
                    }
                    request
                })
                .collect();
            for (field, expected, actual) in [
                ("result", step["result"].clone(), result),
                (
                    "requests",
                    Value::Array(expected),
                    Value::Array(server.take()),
                ),
            ] {
                if !same(&expected, &actual) {
                    failures.push(format!(
                        "{name}#{index} {field}\n  期望 {}\n  实际 {}",
                        brief(&expected),
                        brief(&actual)
                    ));
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} 处与 Python 契约不一致：\n{}",
        failures.len(),
        failures.join("\n")
    );
    assert_eq!(json!(steps), contract["meta"]["steps"]);
}
