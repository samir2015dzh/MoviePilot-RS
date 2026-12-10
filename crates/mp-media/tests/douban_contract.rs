//! 豆瓣契约回放：`contracts/douban/scenarios.json`（经 mock 代理的端到端场景）与
//! `contracts/douban/units.json`（纯函数样例）。录制由 `scripts/export_douban_contract.py` 驱动真实
//! Python 代码生成，时间戳与 User-Agent 选择固定，密钥为假值。

mod support;

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use mp_media::douban::api::{self, DoubanApi, DoubanCache, DoubanConfig, Page, PersonWorkQuery};
use mp_media::douban::plan::{self, DetailState};
use mp_media::douban::{DoubanError, DoubanModule, ImageTarget, QueryValue, SourceSettings, json};
use mp_media::text::Record;
use mp_media::tmdb::MatchMeta;
use mp_media::zh::{ChineseConverter, TableConverter};
use mp_meta::{MediaSource, MediaType, ParseOptions};
use serde_json::{Map, Value, json};
use support::MockProxy;

fn contract_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/douban")
}

fn load(name: &str) -> Value {
    let path = contract_dir().join(name);
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
    serde_json::from_str(&text).unwrap()
}

/// 把限流等待秒数规范化为 `<wait>`（与导出脚本一致）。
fn normalize_message(message: &str) -> String {
    let marker = " 秒后";
    let mut out = String::new();
    let mut rest = message;
    while let Some(index) = rest.find(marker) {
        let head = &rest[..index];
        let start = head
            .char_indices()
            .rev()
            .take_while(|(_, c)| c.is_ascii_digit() || *c == '.')
            .last()
            .map_or(index, |(position, _)| position);
        let number = &head[start..];
        let is_wait = number
            .split_once('.')
            .is_some_and(|(int, frac)| !int.is_empty() && frac.len() == 2);
        out.push_str(&head[..start]);
        out.push_str(if is_wait { "<wait>" } else { number });
        out.push_str(marker);
        rest = &rest[index + marker.len()..];
    }
    out.push_str(rest);
    out
}

fn media_type(value: Option<&Value>) -> Option<MediaType> {
    value
        .and_then(Value::as_str)
        .map(|text| MediaType::from_zh(text).unwrap_or_else(|| panic!("未知类型 {text}")))
}

fn media_type_value(value: Option<MediaType>) -> Value {
    value.map_or(Value::Null, |media_type| json!(media_type.as_str()))
}

fn sources_of(value: Option<&Value>) -> Option<Vec<MediaSource>> {
    let parse =
        |text: &str| MediaSource::normalize(text).unwrap_or_else(|| panic!("未知来源 {text}"));
    match value? {
        Value::Null => None,
        Value::String(text) => Some(vec![parse(text)]),
        Value::Array(items) => Some(
            items
                .iter()
                .map(|item| parse(item.as_str().unwrap()))
                .collect(),
        ),
        other => panic!("来源格式 {other}"),
    }
}

fn make_meta(spec: &Value) -> MatchMeta {
    let text = |key: &str| spec.get(key).and_then(Value::as_str).map(str::to_owned);
    MatchMeta {
        media_type: media_type(spec.get("type")).unwrap_or(MediaType::Unknown),
        cn_name: text("cn_name"),
        en_name: text("en_name"),
        year: text("year"),
        begin_season: spec.get("begin_season").and_then(Value::as_i64),
    }
}

fn meta_state(meta: &MatchMeta) -> Value {
    json!({"type": meta.media_type.as_str(), "name": plan::meta_name(meta)})
}

fn converter(units: &Value) -> Arc<TableConverter> {
    let pairs = units["zhconv"].as_array().unwrap().iter().map(|entry| {
        (
            entry["text"].as_str().unwrap().to_owned(),
            entry["value"].as_str().unwrap().to_owned(),
        )
    });
    Arc::new(TableConverter::new(pairs))
}

fn page(kwargs: &Value) -> Page {
    let int = |key: &str, default: i64| match kwargs.get(key) {
        None => Some(default),
        Some(value) => value.as_i64(),
    };
    Page {
        start: int("start", 0),
        count: int("count", 20),
        ts: kwargs.get("ts").and_then(Value::as_str).map(str::to_owned),
    }
}

fn text_arg(kwargs: &Value, key: &str) -> String {
    match kwargs.get(key) {
        Some(Value::String(text)) => text.clone(),
        Some(other) => mp_media::text::py_str(other),
        None => panic!("缺少参数 {key}"),
    }
}

fn opt_text(kwargs: &Value, key: &str) -> Option<String> {
    kwargs.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn flag(kwargs: &Value, key: &str) -> bool {
    kwargs.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn record_value(record: Option<Record>) -> Value {
    record.map_or(Value::Null, Value::Object)
}

fn records(items: Vec<Record>) -> Value {
    Value::Array(items.into_iter().map(Value::Object).collect())
}

/// 回放一次调用的结果；`Err` 为（Python 异常类名，消息）。
type CallResult = Result<Value, (String, String)>;

fn wrap(result: Result<Value, DoubanError>) -> CallResult {
    result.map_err(|err| {
        (
            err.python_class().to_owned(),
            normalize_message(&err.to_string()),
        )
    })
}

struct Harness {
    proxy: MockProxy,
    meta: Value,
    converter: Arc<TableConverter>,
}

impl Harness {
    fn module(&self, ua_counter: &Arc<AtomicUsize>, sleeps: &Arc<Mutex<Vec<u64>>>) -> DoubanModule {
        let call_ts = self.meta["call_ts"].as_str().unwrap().to_owned();
        let counter = ua_counter.clone();
        let config = DoubanConfig {
            api_key: self.meta["fake_api_key"].as_str().unwrap().to_owned(),
            api_key2: self.meta["fake_api_key2"].as_str().unwrap().to_owned(),
            proxy: Some(self.proxy.url()),
            call_ts: Arc::new(move || call_ts.clone()),
            load_ts: self.meta["load_ts"].as_str().unwrap().to_owned(),
            pick_user_agent: Arc::new(move |len| counter.fetch_add(1, Ordering::SeqCst) % len),
            ..DoubanConfig::default()
        };
        let cache = Arc::new(DoubanCache::new(256, std::time::Duration::from_hours(24)));
        let recorded = sleeps.clone();
        DoubanModule::new(DoubanApi::new(config, cache))
            .with_converter(self.converter.clone())
            .with_sleeper(Arc::new(move |secs| {
                recorded.lock().unwrap().push(secs);
                Box::pin(async {})
            }))
    }
}

fn apply_settings(module: &DoubanModule, current: &mut SourceSettings, overrides: Option<&Value>) {
    if let Some(Value::Object(overrides)) = overrides {
        for (key, value) in overrides {
            let value = value.as_str().unwrap().to_owned();
            match key.as_str() {
                "SEARCH_SOURCE" => current.search_source = value,
                "RECOGNIZE_SOURCE" => current.recognize_source = value,
                other => panic!("未知设置 {other}"),
            }
        }
    }
    module.set_sources(current.clone());
}

async fn run_api(api: &DoubanApi, method: &str, kwargs: &Value) -> CallResult {
    let result = match method {
        "async_search" => {
            api.search(&text_arg(kwargs, "keyword"), &page(kwargs))
                .await
        }
        "async_movie_search" => {
            api.movie_search(&text_arg(kwargs, "keyword"), &page(kwargs))
                .await
        }
        "async_tv_search" => {
            api.tv_search(&text_arg(kwargs, "keyword"), &page(kwargs))
                .await
        }
        "async_book_search" => {
            api.book_search(&text_arg(kwargs, "keyword"), &page(kwargs))
                .await
        }
        "async_group_search" => {
            api.group_search(&text_arg(kwargs, "keyword"), &page(kwargs))
                .await
        }
        "async_person_search" => {
            api.person_search(&text_arg(kwargs, "keyword"), &page(kwargs))
                .await
        }
        "async_movie_detail" => api.movie_detail(&text_arg(kwargs, "subject_id")).await,
        "async_movie_celebrities" => api.movie_celebrities(&text_arg(kwargs, "subject_id")).await,
        "async_tv_detail" => api.tv_detail(&text_arg(kwargs, "subject_id")).await,
        "async_tv_celebrities" => api.tv_celebrities(&text_arg(kwargs, "subject_id")).await,
        "async_book_detail" => api.book_detail(&text_arg(kwargs, "subject_id")).await,
        "async_doulist_detail" => api.doulist_detail(&text_arg(kwargs, "subject_id")).await,
        "async_person_detail" => api.person_detail(&text_arg(kwargs, "subject_id")).await,
        "async_doulist_items" => {
            api.doulist_items(&text_arg(kwargs, "subject_id"), &page(kwargs))
                .await
        }
        "async_movie_recommendations" => {
            api.movie_recommendations(&text_arg(kwargs, "subject_id"), &page(kwargs))
                .await
        }
        "async_tv_recommendations" => {
            api.tv_recommendations(&text_arg(kwargs, "subject_id"), &page(kwargs))
                .await
        }
        "async_movie_photos" => {
            api.movie_photos(&text_arg(kwargs, "subject_id"), &page(kwargs))
                .await
        }
        "async_tv_photos" => {
            api.tv_photos(&text_arg(kwargs, "subject_id"), &page(kwargs))
                .await
        }
        "async_person_work" => {
            let defaults = PersonWorkQuery::default();
            let query = PersonWorkQuery {
                page: page(kwargs),
                sort_by: kwargs
                    .get("sort_by")
                    .map_or(defaults.sort_by, |v| v.as_str().map(str::to_owned)),
                collection_title: kwargs
                    .get("collection_title")
                    .map_or(defaults.collection_title, |v| v.as_str().map(str::to_owned)),
            };
            api.person_work(&text_arg(kwargs, "subject_id"), &query)
                .await
        }
        "async_imdbid" => {
            api.imdbid(
                &text_arg(kwargs, "imdbid"),
                opt_text(kwargs, "ts").as_deref(),
            )
            .await
        }
        other => panic!("未知接口 {other}"),
    };
    wrap(result.map(|value| value.unwrap_or(Value::Null)))
}

#[allow(clippy::too_many_lines)]
async fn run_module(module: &DoubanModule, method: &str, kwargs: &Value) -> CallResult {
    let mtype = media_type(kwargs.get("mtype"));
    let sources = sources_of(kwargs.get("media_source"));
    let result = match method {
        "test" => {
            let (ok, message) = module.test().await;
            Ok(json!([ok, message]))
        }
        "async_match_doubaninfo" => module
            .match_doubaninfo(
                &text_arg(kwargs, "name"),
                opt_text(kwargs, "imdbid").as_deref(),
                mtype,
                opt_text(kwargs, "year").as_deref(),
                kwargs.get("season").and_then(Value::as_i64),
                flag(kwargs, "raise_exception"),
            )
            .await
            .map(record_value),
        "async_douban_info" => module
            .douban_info(
                &text_arg(kwargs, "doubanid"),
                mtype,
                flag(kwargs, "raise_exception"),
            )
            .await
            .map(record_value),
        "async_search_medias" => {
            let meta = make_meta(&kwargs["meta"]);
            module
                .search_medias(&meta, sources.as_deref())
                .await
                .map(|medias| {
                    medias.map_or(Value::Null, |medias| {
                        Value::Array(
                            medias
                                .into_iter()
                                .map(|media| {
                                    json!({
                                        "douban_info": media.info,
                                        "season": media.season,
                                        "season_suffix": media.season_suffix,
                                    })
                                })
                                .collect(),
                        )
                    })
                })
        }
        "async_search_persons" => module
            .search_persons(&text_arg(kwargs, "name"), sources.as_deref())
            .await
            .map(|persons| persons.map_or(Value::Null, records)),
        "async_douban_movie_credits" => module
            .movie_credits(&text_arg(kwargs, "doubanid"))
            .await
            .map(records),
        "async_douban_tv_credits" => module
            .tv_credits(&text_arg(kwargs, "doubanid"))
            .await
            .map(records),
        "async_douban_movie_recommend" => module
            .movie_recommend(&text_arg(kwargs, "doubanid"))
            .await
            .map(|items| json!({"douban_infos": items})),
        "async_douban_tv_recommend" => module
            .tv_recommend(&text_arg(kwargs, "doubanid"))
            .await
            .map(|items| json!({"douban_infos": items})),
        "async_douban_person_detail" => module
            .person_detail(&text_arg(kwargs, "person_id"))
            .await
            .map(Value::Object),
        "async_douban_person_credits" => module
            .person_credits(
                &text_arg(kwargs, "person_id"),
                kwargs.get("page").and_then(Value::as_i64).unwrap_or(1),
            )
            .await
            .map(|items| json!({"douban_infos": items})),
        "async_obtain_images" => {
            let spec = &kwargs["media"];
            let mut media = ImageTarget {
                media_type: media_type(spec.get("type")),
                media_source: sources_of(spec.get("media_source")).map(|s| s[0]),
                douban_id: opt_text(spec, "douban_id"),
                backdrop_path: opt_text(spec, "backdrop_path"),
            };
            module
                .obtain_images(&mut media)
                .await
                .map(|()| json!({"backdrop_path": media.backdrop_path}))
        }
        "async_recognize_media" => {
            let mut meta = kwargs.get("meta").filter(|m| !m.is_null()).map(make_meta);
            let media_id = opt_text(kwargs, "media_id");
            let source = sources.map(|s| s[0]);
            module
                .recognize_media(meta.as_mut(), mtype, source, media_id.as_deref())
                .await
                .map(|result| {
                    json!({
                        "result": record_value(result),
                        "meta": meta.as_ref().map_or(Value::Null, meta_state),
                    })
                })
        }
        other => panic!("未知模块方法 {other}"),
    };
    wrap(result)
}

/// 把 Rust 结果与录制结果比较（`MediaInfo` 投影属于 #36，只比较 `douban_info` 与季信息）。
fn compare_value(scenario: &str, index: usize, method: &str, actual: &Value, expected: &Value) {
    let context = format!("{scenario} 第 {index} 次调用 {method}");
    match method {
        "async_search_medias" => {
            if expected.is_null() {
                assert!(actual.is_null(), "{context}: {actual}");
                return;
            }
            let actual = actual
                .as_array()
                .unwrap_or_else(|| panic!("{context}: {actual}"));
            let expected = expected.as_array().unwrap();
            assert_eq!(actual.len(), expected.len(), "{context}");
            for (got, want) in actual.iter().zip(expected) {
                assert_eq!(got["douban_info"], want["douban_info"], "{context}");
                // 投影类型为电视剧时 Python 追加季后缀并设置季号；其余情况的季号来自 MediaInfo 投影（#36）
                if want["type"] == json!("电视剧") && !got["season"].is_null() {
                    assert_eq!(got["season"], want["season"], "{context}");
                    let suffix = got["season_suffix"].as_str().unwrap();
                    assert!(
                        want["title"].as_str().unwrap().ends_with(suffix),
                        "{context}"
                    );
                }
            }
        }
        "async_douban_movie_recommend"
        | "async_douban_tv_recommend"
        | "async_douban_person_credits" => {
            let infos: Vec<Value> = expected
                .as_array()
                .unwrap()
                .iter()
                .map(|media| media["douban_info"].clone())
                .collect();
            assert_eq!(actual["douban_infos"], Value::Array(infos), "{context}");
        }
        "async_recognize_media" => {
            let want = &expected["result"];
            let info = if want.is_null() {
                Value::Null
            } else {
                want["douban_info"].clone()
            };
            assert_eq!(actual["result"], info, "{context}");
            assert_eq!(actual["meta"], expected["meta"], "{context}");
        }
        _ => assert_eq!(actual, expected, "{context}"),
    }
}

fn compare_requests(scenario: &Value, actual: &[Value]) {
    let name = scenario["name"].as_str().unwrap();
    let expected = scenario["requests"].as_array().unwrap();
    assert_eq!(
        actual.len(),
        expected.len(),
        "{name}: 请求数不同\n实际 {actual:#?}\n期望 {expected:#?}"
    );
    for (index, (got, want)) in actual.iter().zip(expected).enumerate() {
        let mut got = got.clone();
        let mut want = want.clone();
        if name == "module_test" {
            // test() 走同步 requests，请求头由各自的 HTTP 栈决定
            got.as_object_mut().unwrap().remove("headers");
            want.as_object_mut().unwrap().remove("headers");
        }
        assert_eq!(got, want, "{name}: 第 {index} 个请求");
    }
}

async fn run_scenario(harness: &Harness, scenario: &Value) {
    let name = scenario["name"].as_str().unwrap();
    let ua_counter = Arc::new(AtomicUsize::new(0));
    let sleeps = Arc::new(Mutex::new(Vec::new()));
    let module = harness.module(&ua_counter, &sleeps);
    let mut sources = SourceSettings::default();
    apply_settings(&module, &mut sources, scenario.get("settings"));
    let drops = scenario
        .get("drop_connects")
        .and_then(Value::as_u64)
        .map_or(0, |n| usize::try_from(n).unwrap());
    harness
        .proxy
        .configure(scenario["routes"].as_array().unwrap(), drops);
    let expected = scenario["results"].as_array().unwrap();
    for (index, call) in scenario["calls"].as_array().unwrap().iter().enumerate() {
        let kwargs = call.get("kwargs").cloned().unwrap_or_else(|| json!({}));
        let method = call.get("method").and_then(Value::as_str).unwrap_or("");
        let result = match call["target"].as_str().unwrap() {
            "api" => run_api(module.api(), method, &kwargs).await,
            "module" => run_module(&module, method, &kwargs).await,
            "clear_cache" => {
                module.clear_cache();
                Ok(Value::Null)
            }
            "settings" => {
                apply_settings(&module, &mut sources, call.get("settings"));
                Ok(Value::Null)
            }
            other => panic!("未知调用 {other}"),
        };
        let want = &expected[index];
        match (&result, want.get("raises")) {
            (Err((class, message)), Some(raises)) => {
                assert_eq!(class, raises.as_str().unwrap(), "{name} 第 {index} 次调用");
                assert_eq!(
                    message,
                    want["message"].as_str().unwrap(),
                    "{name} 第 {index} 次调用"
                );
            }
            (Ok(value), None) => compare_value(name, index, method, value, &want["value"]),
            _ => panic!("{name} 第 {index} 次调用：实际 {result:?}，期望 {want}"),
        }
    }
    let (log, unmatched) = harness.proxy.take();
    assert!(unmatched.is_empty(), "{name}: 未匹配的请求 {unmatched:?}");
    compare_requests(scenario, &log);
    let sleeps = sleeps.lock().unwrap().clone();
    assert_eq!(json!(sleeps), scenario["sleeps"], "{name}: 重试等待");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenarios_replay() {
    let document = load("scenarios.json");
    let units = load("units.json");
    let materials: Map<String, Value> = document["materials"].as_object().unwrap().clone();
    let proxy = MockProxy::start(materials).await;
    proxy.set_fallback(json!({"status": 404, "json": {"code": 404, "msg": "not_found"}}));
    let harness = Harness {
        proxy,
        meta: document["meta"].clone(),
        converter: converter(&units),
    };
    let scenarios = document["scenarios"].as_array().unwrap();
    assert_eq!(
        scenarios.len(),
        usize::try_from(document["meta"]["count"].as_u64().unwrap()).unwrap()
    );
    for scenario in scenarios {
        run_scenario(&harness, scenario).await;
    }
}

fn kwargs_of(value: &Value) -> Vec<(String, QueryValue)> {
    value
        .as_object()
        .unwrap()
        .iter()
        .map(|(key, value)| (key.clone(), QueryValue::from_json(value)))
        .collect()
}

fn params_json(params: &[(String, QueryValue)]) -> Value {
    Value::Array(
        params
            .iter()
            .map(|(key, value)| json!([key, value.to_json()]))
            .collect(),
    )
}

fn bytes_of(entry: &Value) -> Vec<u8> {
    if let Some(hex) = entry.get("hex").and_then(Value::as_str) {
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect()
    } else {
        entry["text"].as_str().unwrap().as_bytes().to_vec()
    }
}

#[allow(clippy::too_many_lines)]
#[test]
fn units_replay() {
    let units = load("units.json");
    let meta = &units["meta"];
    let mut checked = 0usize;
    let call_ts = meta["call_ts"].as_str().unwrap().to_owned();
    let config = DoubanConfig {
        api_key: meta["fake_api_key"].as_str().unwrap().to_owned(),
        api_key2: meta["fake_api_key2"].as_str().unwrap().to_owned(),
        call_ts: Arc::new(move || call_ts.clone()),
        load_ts: meta["load_ts"].as_str().unwrap().to_owned(),
        ..DoubanConfig::default()
    };
    let client = DoubanApi::new(
        config,
        Arc::new(DoubanCache::new(1, std::time::Duration::from_secs(1))),
    );
    let converter = converter(&units);
    let options = ParseOptions::default_shared();

    for entry in units["sign"].as_array().unwrap() {
        let method = entry.get("method").and_then(Value::as_str).unwrap_or("GET");
        let sig = api::sign(
            entry["url"].as_str().unwrap(),
            entry["ts"].as_str().unwrap(),
            method,
        );
        assert_eq!(json!(sig), entry["sig"], "sign {entry}");
        checked += 1;
    }
    for entry in units["prepare_get"].as_array().unwrap() {
        let (url, params) = client.prepare_get(
            entry["path"].as_str().unwrap(),
            &kwargs_of(&entry["kwargs"]),
        );
        assert_eq!(json!(url), entry["url"], "prepare_get {entry}");
        assert_eq!(params_json(&params), entry["params"], "prepare_get {entry}");
        checked += 1;
    }
    for entry in units["prepare_post"].as_array().unwrap() {
        let (url, params) = client.prepare_post(
            entry["path"].as_str().unwrap(),
            &kwargs_of(&entry["kwargs"]),
        );
        assert_eq!(json!(url), entry["url"], "prepare_post {entry}");
        assert_eq!(
            params_json(&params),
            entry["params"],
            "prepare_post {entry}"
        );
        checked += 1;
    }
    for entry in units["handle_response"].as_array().unwrap() {
        let status = entry["status"].as_u64().map(|s| u16::try_from(s).unwrap());
        let body = entry.get("body").and_then(Value::as_str).unwrap_or("");
        match api::handle_response(status, body.as_bytes()) {
            Ok(value) => assert_eq!(
                value.unwrap_or(Value::Null),
                entry["value"],
                "handle_response {entry}"
            ),
            Err(err) => {
                assert_eq!(
                    json!(err.python_class()),
                    entry["raises"],
                    "handle_response {entry}"
                );
                assert_eq!(
                    json!(err.to_string()),
                    entry["message"],
                    "handle_response {entry}"
                );
            }
        }
        checked += 1;
    }
    for entry in units["classify_detail"].as_array().unwrap() {
        let info = Some(&entry["info"]).filter(|v| !v.is_null());
        let state: DetailState = plan::classify_detail(info);
        assert_eq!(
            json!(state.as_str()),
            entry["value"],
            "classify_detail {entry}"
        );
        checked += 1;
    }
    for entry in units["detail_order"].as_array().unwrap() {
        let order: Vec<Value> = plan::detail_order(media_type(entry.get("mtype")))
            .into_iter()
            .map(|t| json!(t.as_str()))
            .collect();
        assert_eq!(Value::Array(order), entry["order"], "detail_order {entry}");
        checked += 1;
    }
    for entry in units["search_plan"].as_array().unwrap() {
        let sources = sources_of(entry.get("media_source"));
        let result = plan::search_plan(
            entry["query"].as_str(),
            sources.as_deref(),
            entry["search_source"].as_str().unwrap(),
        );
        assert_eq!(
            json!(result.enabled),
            entry["enabled"],
            "search_plan {entry}"
        );
        assert_eq!(
            json!(result.query),
            entry["plan_query"],
            "search_plan {entry}"
        );
        checked += 1;
    }
    for entry in units["prepare_search_names"].as_array().unwrap() {
        let names = plan::prepare_search_names(&make_meta(&entry["meta"]), converter.as_ref());
        assert_eq!(json!(names), entry["names"], "prepare_search_names {entry}");
        checked += 1;
    }
    for entry in units["process_imdbid"].as_array().unwrap() {
        let mut result = entry["result"].clone();
        let value = plan::process_imdbid(Some(&mut result).filter(|v| !v.is_null()));
        assert_eq!(
            value.unwrap_or(Value::Null),
            entry["value"],
            "process_imdbid {entry}"
        );
        assert_eq!(result, entry["after"], "process_imdbid {entry}");
        checked += 1;
    }
    for entry in units["process_search"].as_array().unwrap() {
        let result = Some(&entry["result"]).filter(|v| !v.is_null());
        let outcome = plan::process_search(
            result,
            entry["name"].as_str().unwrap(),
            media_type(entry.get("mtype")),
            entry.get("year").and_then(Value::as_str),
            entry.get("season").and_then(Value::as_i64),
            &options,
        );
        match outcome {
            Ok(record) => assert_eq!(
                Value::Object(record),
                entry["value"],
                "process_search {entry}"
            ),
            Err(err) => {
                assert_eq!(
                    json!(err.python_class()),
                    entry["raises"],
                    "process_search {entry}"
                );
                assert_eq!(
                    json!(normalize_message(&err.to_string())),
                    entry["message"],
                    "process_search {entry}"
                );
            }
        }
        checked += 1;
    }
    for entry in units["build_search_medias"].as_array().unwrap() {
        let medias = plan::build_search_medias(
            &make_meta(&entry["meta"]),
            Some(&entry["items"]).filter(|v| !v.is_null()),
        );
        let actual = Value::Array(
            medias
                .into_iter()
                .map(|media| json!({"douban_info": media.info, "season": media.season, "season_suffix": media.season_suffix}))
                .collect(),
        );
        compare_value(
            "units",
            checked,
            "async_search_medias",
            &actual,
            &entry["value"],
        );
        checked += 1;
    }
    for entry in units["project_person_search"].as_array().unwrap() {
        let persons = plan::project_person_search(
            entry["name"].as_str().unwrap(),
            Some(&entry["result"]).filter(|v| !v.is_null()),
        );
        assert_eq!(
            records(persons),
            entry["value"],
            "project_person_search {entry}"
        );
        checked += 1;
    }
    for entry in units["celebrity_data"].as_array().unwrap() {
        let mut result = entry["result"].clone();
        let persons = if mp_media::text::truthy(Some(&result)) {
            plan::celebrity_persons(&mut result)
        } else {
            Vec::new()
        };
        assert_eq!(records(persons), entry["value"], "celebrity_data {entry}");
        assert_eq!(result, entry["after"], "celebrity_data {entry}");
        checked += 1;
    }
    for entry in units["recommendations"].as_array().unwrap() {
        let items = plan::recommendations(Some(&entry["recommend"]).filter(|v| !v.is_null()));
        let expected: Vec<Value> = entry["value"]
            .as_array()
            .unwrap()
            .iter()
            .map(|media| media["douban_info"].clone())
            .collect();
        assert_eq!(
            records(items),
            Value::Array(expected),
            "recommendations {entry}"
        );
        checked += 1;
    }
    for entry in units["merge_celebrities"].as_array().unwrap() {
        let mut info = entry["info"].clone();
        plan::merge_celebrities(
            &mut info,
            Some(&entry["celebrities"]).filter(|v| !v.is_null()),
        );
        assert_eq!(info, entry["value"], "merge_celebrities {entry}");
        checked += 1;
    }
    for entry in units["douban_images"].as_array().unwrap() {
        let mut backdrop = entry["before"].as_str().map(str::to_owned);
        plan::apply_images(&mut backdrop, Some(&entry["info"]).filter(|v| !v.is_null()));
        assert_eq!(
            json!(backdrop),
            entry["backdrop_path"],
            "douban_images {entry}"
        );
        checked += 1;
    }
    for entry in units["video_plan"].as_array().unwrap() {
        let mut meta = entry.get("meta").filter(|m| !m.is_null()).map(make_meta);
        let result = plan::video_plan(
            meta.as_ref(),
            media_type(entry.get("mtype")),
            entry.get("douban_id").and_then(Value::as_str),
            entry.get("effective_source").and_then(Value::as_str),
            converter.as_ref(),
        );
        let actual = result.map_or(Value::Null, |video| {
            let prepared = plan::prepare_video_plan(&video, meta.as_mut());
            json!({
                "media_type": media_type_value(video.media_type),
                "douban_id": video.douban_id,
                "search_names": video.search_names,
                "prepared": prepared,
                "meta_type": meta.as_ref().map(|m| m.media_type.as_str()),
            })
        });
        assert_eq!(actual, entry["plan"], "video_plan {entry}");
        checked += 1;
    }
    for entry in units["json_error"].as_array().unwrap() {
        match json::loads(&bytes_of(entry)) {
            Ok(value) => {
                assert!(entry["message"].is_null(), "json_error {entry}: {value}");
                assert_eq!(value, entry["value"], "json_error {entry}");
            }
            Err(err) => {
                assert_eq!(
                    json!(err.python_class()),
                    entry["class"],
                    "json_error {entry}"
                );
                assert_eq!(
                    json!(err.to_string()),
                    entry["message"],
                    "json_error {entry}"
                );
            }
        }
        checked += 1;
    }
    let zhconv = units["zhconv"].as_array().unwrap();
    for entry in zhconv {
        assert_eq!(entry["target"], json!("zh-hans"));
        assert_eq!(
            json!(converter.to_hans(entry["text"].as_str().unwrap())),
            entry["value"]
        );
    }
    checked += zhconv.len();

    let constants = &units["constants"];
    let urls: Map<String, Value> = api::URLS
        .iter()
        .map(|(key, path)| ((*key).to_owned(), json!(path)))
        .collect();
    assert_eq!(Value::Object(urls), constants["urls"]);
    assert_eq!(json!(api::USER_AGENTS), constants["user_agents"]);
    assert_eq!(json!(api::BASE_URL), constants["base_url"]);
    assert_eq!(json!(api::API_URL), constants["api_url"]);
    assert_eq!(
        json!(mp_config::NORMAL_USER_AGENT),
        constants["normal_user_agent"]
    );
    let sha = |text: &str| {
        use sha2::Digest as _;
        sha2::Sha256::digest(text.as_bytes())
            .iter()
            .fold(String::new(), |mut out, byte| {
                use std::fmt::Write as _;
                let _ = write!(out, "{byte:02x}");
                out
            })
    };
    assert_eq!(json!(sha(api::API_KEY)), constants["key_sha256"]["api_key"]);
    assert_eq!(
        json!(sha(api::API_KEY2)),
        constants["key_sha256"]["api_key2"]
    );
    assert_eq!(
        json!(sha(api::API_SECRET_KEY)),
        constants["key_sha256"]["api_secret_key"]
    );
    let settings = mp_config::Settings::load_with(
        mp_config::Environment::new(Vec::<(String, String)>::new()),
        Vec::new(),
    )
    .expect("默认配置可以加载");
    assert_eq!(constants["cache_maxsize"], json!(settings.conf().douban));
    assert_eq!(constants["cache_ttl"], json!(settings.conf().meta));
    for limiter in constants["limiter"].as_array().unwrap() {
        assert!(["douban_info", "match_doubaninfo"].contains(&limiter["source"].as_str().unwrap()));
        assert_eq!(
            limiter["base_wait"],
            json!(mp_media::douban::limiter::BASE_WAIT)
        );
        assert_eq!(
            limiter["max_wait"],
            json!(mp_media::douban::limiter::MAX_WAIT)
        );
        assert_eq!(
            limiter["backoff_factor"],
            json!(mp_media::douban::limiter::BACKOFF_FACTOR)
        );
    }
    assert_eq!(
        checked,
        usize::try_from(meta["count"].as_u64().unwrap()).unwrap()
    );
}

/// 最小接线：从部署配置构造豆瓣模块。
#[test]
fn module_from_settings() {
    let env = mp_config::Environment::new(vec![
        ("SEARCH_SOURCE".to_owned(), "themoviedb,douban".to_owned()),
        ("RECOGNIZE_SOURCE".to_owned(), "douban".to_owned()),
        ("PROXY_HOST".to_owned(), "http://127.0.0.1:7890".to_owned()),
    ]);
    let settings = mp_config::Settings::load_with(env, Vec::new()).expect("配置可以加载");
    let config = DoubanConfig::from_settings(&settings);
    assert_eq!(config.api_key, api::API_KEY);
    assert_eq!(config.api_key2, api::API_KEY2);
    // Python 豆瓣客户端不走系统代理
    assert!(config.proxy.is_none());
    assert_eq!(config.timeout, api::REQUEST_TIMEOUT);
    assert_eq!(config.load_ts.len(), 8);
    let module = DoubanModule::from_settings(&settings);
    assert_eq!(module.name(), "豆瓣");
    assert_eq!(module.priority(), 2);
    assert!(format!("{module:?}").contains("themoviedb,douban"));
}
