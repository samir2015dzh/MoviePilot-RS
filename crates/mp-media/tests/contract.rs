//! 回放 `contracts/tmdb/` 与 `contracts/fanart/` 的 Python 录制：同样的 mock 响应下，
//! Rust 发出的请求序列与返回结果必须与 Python 一致。
//!
//! 归一化（只针对天然不确定或传输层实现差异的部分）：
//! - Fanart 请求的 `user-agent`：Python 是 httpx 默认值 `python-httpx2/<版本>`，mp-http 不设置默认 UA；
//! - 结果比较用 `pyjson::dumps_default`，键顺序也参与比较。

mod support;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use mp_core::pyjson::dumps_default;
use mp_media::cache::{TlruCache, seconds};
use mp_media::fanart::{FanartClient, FanartConfig, FanartMedia, Purpose};
use mp_media::tmdb::client::{MediaPath, ResponseCache, TmdbClient, TmdbConfig};
use mp_media::tmdb::plan::{media_type_of, media_type_value};
use mp_media::tmdb::{MatchMeta, MatchRequest, TmdbApi, TmdbError};
use mp_media::{Record, TableConverter};
use mp_meta::MediaType;
use serde_json::{Map, Value, json};
use support::MockProxy;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn load(path: &str) -> Value {
    let text = std::fs::read_to_string(repo_root().join(path)).unwrap();
    serde_json::from_str(&text).unwrap()
}

/// 场景级配置（Python 的 `settings` 覆盖项）。
struct Settings {
    tmdb_api_key: String,
    tmdb_locale: String,
    tmdb_api_domain: String,
    fanart: FanartConfig,
}

impl Settings {
    fn new(overrides: Option<&Value>, fake_key: &str, proxy: &str) -> Self {
        let mut settings = Self {
            tmdb_api_key: fake_key.to_owned(),
            tmdb_locale: "zh".to_owned(),
            tmdb_api_domain: "api.themoviedb.org".to_owned(),
            fanart: FanartConfig {
                enable: true,
                lang: "zh,en".to_owned(),
                api_key: fake_key.to_owned(),
                scrap_4k_background: true,
                proxy: Some(proxy.to_owned()),
                base_url: mp_media::fanart::DEFAULT_BASE_URL.to_owned(),
                timeout: Duration::from_secs(10),
            },
        };
        settings.apply(overrides);
        settings
    }

    fn apply(&mut self, overrides: Option<&Value>) {
        let Some(overrides) = overrides.and_then(Value::as_object) else {
            return;
        };
        for (key, value) in overrides {
            match key.as_str() {
                "TMDB_API_KEY" => value.as_str().unwrap().clone_into(&mut self.tmdb_api_key),
                "TMDB_LOCALE" => value.as_str().unwrap().clone_into(&mut self.tmdb_locale),
                "TMDB_API_DOMAIN" => value
                    .as_str()
                    .unwrap()
                    .clone_into(&mut self.tmdb_api_domain),
                "FANART_ENABLE" => self.fanart.enable = value.as_bool().unwrap(),
                "FANART_LANG" => value.as_str().unwrap().clone_into(&mut self.fanart.lang),
                "FANART_API_KEY" => value.as_str().unwrap().clone_into(&mut self.fanart.api_key),
                "SCRAP_4K_BACKGROUND" => self.fanart.scrap_4k_background = value.as_bool().unwrap(),
                other => panic!("未支持的配置覆盖 {other}"),
            }
        }
    }
}

struct Harness {
    proxy: MockProxy,
    converter: Arc<TableConverter>,
    fake_key: String,
    constants: Value,
}

struct ScenarioContext {
    settings: Settings,
    cache: Arc<ResponseCache>,
    fanart: FanartClient,
}

impl Harness {
    fn api(&self, context: &ScenarioContext, language: Option<&str>) -> TmdbApi {
        let language = [
            language.unwrap_or(""),
            context.settings.tmdb_locale.as_str(),
        ]
        .into_iter()
        .find(|value| !value.is_empty())
        .unwrap_or("en-US")
        .to_owned();
        let config = TmdbConfig {
            api_key: context.settings.tmdb_api_key.clone(),
            language,
            domain: context.settings.tmdb_api_domain.clone(),
            proxy: Some(self.proxy.url()),
            user_agent: self.constants["normal_user_agent"]
                .as_str()
                .unwrap()
                .to_owned(),
            timeout: Duration::from_secs(15),
            retry_backoff: Duration::from_millis(20),
            wait_on_rate_limit: true,
            tmdb_locale: context.settings.tmdb_locale.clone(),
        };
        TmdbApi::new(
            TmdbClient::new(config, context.cache.clone()),
            self.converter.clone(),
        )
    }

    async fn run_call(
        &self,
        context: &mut ScenarioContext,
        call: &Value,
    ) -> Result<Value, TmdbError> {
        let kwargs = call.get("kwargs").cloned().unwrap_or_else(|| json!({}));
        let language = call.get("language").and_then(Value::as_str);
        match call["target"].as_str().unwrap() {
            "api" => {
                let api = self.api(context, language);
                run_api(&api, call["method"].as_str().unwrap(), &kwargs).await
            }
            "raw" => {
                let api = self.api(context, language);
                run_raw(api.client(), call).await
            }
            "module" => {
                let api = self.api(context, language);
                run_module(&api, call["method"].as_str().unwrap(), &kwargs).await
            }
            "fanart" => Ok(run_fanart(&context.fanart, call).await),
            "fanart_settings" => {
                context.settings.apply(call.get("settings"));
                context.fanart.set_config(context.settings.fanart.clone());
                Ok(Value::Null)
            }
            other => panic!("未知调用目标 {other}"),
        }
    }
}

fn s<'a>(kwargs: &'a Value, key: &str) -> Option<&'a str> {
    kwargs.get(key).and_then(Value::as_str)
}

fn i(kwargs: &Value, key: &str) -> Option<i64> {
    kwargs.get(key).and_then(Value::as_i64)
}

fn mtype(kwargs: &Value) -> Option<MediaType> {
    kwargs
        .get("mtype")
        .filter(|value| !value.is_null())
        .map(|value| media_type_of(Some(value)).unwrap_or_else(|| panic!("未知类型 {value}")))
}

fn opt(record: Option<Record>) -> Value {
    record.map_or(Value::Null, Value::Object)
}

fn records(items: Vec<Record>) -> Value {
    Value::Array(items.into_iter().map(Value::Object).collect())
}

#[allow(clippy::too_many_lines)]
async fn run_api(api: &TmdbApi, method: &str, kwargs: &Value) -> Result<Value, TmdbError> {
    let tmdbid = || i(kwargs, "tmdbid").unwrap();
    Ok(match method {
        "async_match" => {
            let request = MatchRequest {
                year: s(kwargs, "year").map(str::to_owned),
                season_year: s(kwargs, "season_year").map(str::to_owned),
                season_number: i(kwargs, "season_number"),
                group_seasons: kwargs
                    .get("group_seasons")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
                soft_year: s(kwargs, "soft_year").map(str::to_owned),
                ..MatchRequest::new(s(kwargs, "name").unwrap(), mtype(kwargs).unwrap())
            };
            opt(api.match_media(&request).await?)
        }
        "async_match_multi" => opt(api.match_multi(s(kwargs, "name").unwrap()).await),
        "async_match_by_imdb_id" => opt(api
            .match_by_imdb_id(
                s(kwargs, "imdb_id"),
                mtype(kwargs),
                i(kwargs, "season_number"),
            )
            .await),
        "async_get_info" => opt(api
            .get_info(
                mtype(kwargs),
                tmdbid(),
                kwargs
                    .get("raise_on_connection_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            )
            .await?),
        "async_search_multiis" => records(api.search_multiis(s(kwargs, "title").unwrap()).await?),
        "async_search_movies" => records(
            api.search_movies(s(kwargs, "title").unwrap(), s(kwargs, "year"))
                .await?,
        ),
        "async_search_tvs" => records(
            api.search_tvs(s(kwargs, "title").unwrap(), s(kwargs, "year"))
                .await?,
        ),
        "async_search_persons" => {
            Value::Array(api.search_persons(s(kwargs, "name").unwrap()).await?)
        }
        "async_search_collections" => {
            records(api.search_collections(s(kwargs, "name").unwrap()).await?)
        }
        "async_get_collection" => api
            .get_collection(i(kwargs, "collection_id").unwrap())
            .await
            .map_or(Value::Null, Value::Array),
        "async_get_tv_season_detail" => Value::Object(
            api.get_tv_season_detail(tmdbid(), i(kwargs, "season").unwrap())
                .await,
        ),
        "async_get_tv_episode_detail" => Value::Object(
            api.get_tv_episode_detail(
                tmdbid(),
                i(kwargs, "season").unwrap(),
                i(kwargs, "episode").unwrap(),
            )
            .await,
        ),
        "async_get_movie_images" => Value::Object(
            api.get_movie_images(tmdbid(), s(kwargs, "original_language"))
                .await,
        ),
        "async_get_tv_images" => Value::Object(
            api.get_tv_images(tmdbid(), s(kwargs, "original_language"))
                .await,
        ),
        "async_get_movie_similar" => Value::Array(api.get_movie_similar(tmdbid()).await),
        "async_get_tv_similar" => Value::Array(api.get_tv_similar(tmdbid()).await),
        "async_get_movie_recommend" => Value::Array(api.get_movie_recommend(tmdbid()).await),
        "async_get_tv_recommend" => Value::Array(api.get_tv_recommend(tmdbid()).await),
        "async_get_movie_credits" => Value::Array(
            api.get_movie_credits(tmdbid(), i(kwargs, "page"), i(kwargs, "count"))
                .await,
        ),
        "async_get_tv_credits" => Value::Array(
            api.get_tv_credits(tmdbid(), i(kwargs, "page"), i(kwargs, "count"))
                .await,
        ),
        "async_get_tv_group_seasons" => Value::Array(
            api.get_tv_group_seasons(s(kwargs, "group_id").unwrap())
                .await,
        ),
        "async_get_tv_group_detail" => Value::Object(
            api.get_tv_group_detail(s(kwargs, "group_id").unwrap(), i(kwargs, "season").unwrap())
                .await,
        ),
        "async_get_person_detail" => {
            Value::Object(api.get_person_detail(i(kwargs, "person_id").unwrap()).await)
        }
        "async_get_person_credits" => Value::Array(
            api.get_person_credits(
                i(kwargs, "person_id").unwrap(),
                i(kwargs, "page"),
                i(kwargs, "count"),
            )
            .await,
        ),
        other => panic!("未支持的 TmdbApi 方法 {other}"),
    })
}

fn arg_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

async fn run_raw(client: &TmdbClient, call: &Value) -> Result<Value, TmdbError> {
    let args = call["args"].as_array().unwrap();
    let kwargs = &call["kwargs"];
    let id = || args[0].as_i64().unwrap();
    let kind = match call["object"].as_str().unwrap() {
        "movie" => Some(MediaPath::Movie),
        "tv" => Some(MediaPath::Tv),
        _ => None,
    };
    match (
        call["object"].as_str().unwrap(),
        call["method"].as_str().unwrap(),
    ) {
        (_, "async_keywords") => client.keywords(kind.unwrap(), id()).await,
        (_, "async_alternative_titles") => {
            client
                .alternative_titles(kind.unwrap(), id(), s(kwargs, "country"))
                .await
        }
        (_, "async_translations") => client.translations(kind.unwrap(), id()).await,
        (_, "async_external_ids") => client.external_ids(kind.unwrap(), id()).await,
        ("movie", "async_release_dates") => client.movie_release_dates(id()).await,
        ("tv", "async_content_ratings") => client.tv_content_ratings(id()).await,
        ("tv", "async_episode_groups") => client.tv_episode_groups(id()).await,
        ("find", "async_find_by_tvdb_id") => client.find_by_tvdb_id(&arg_text(&args[0])).await,
        ("find", "async_find_by_imdb_id") => client.find_by_imdb_id(&arg_text(&args[0])).await,
        ("find", "async_find") => {
            client
                .find(&arg_text(&args[0]), args[1].as_str().unwrap())
                .await
        }
        (object, method) => panic!("未支持的原始接口 {object}.{method}"),
    }
}

fn meta(value: Option<&Value>) -> Option<MatchMeta> {
    let value = value.filter(|value| !value.is_null())?;
    Some(MatchMeta {
        media_type: media_type_of(value.get("type")).unwrap_or(MediaType::Unknown),
        cn_name: s(value, "cn_name").map(str::to_owned),
        en_name: s(value, "en_name").map(str::to_owned),
        year: s(value, "year").map(str::to_owned),
        begin_season: i(value, "begin_season"),
    })
}

async fn run_module(api: &TmdbApi, method: &str, kwargs: &Value) -> Result<Value, TmdbError> {
    Ok(match method {
        "_async_search_by_name" => {
            let meta = meta(kwargs.get("meta")).unwrap();
            let group_seasons = kwargs["group_seasons"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            opt(api
                .search_by_name(s(kwargs, "name").unwrap(), &meta, &group_seasons)
                .await?)
        }
        "async_match_tmdbinfo" => opt(api
            .match_tmdbinfo(
                s(kwargs, "name").unwrap_or(""),
                mtype(kwargs),
                s(kwargs, "year"),
                i(kwargs, "season"),
                s(kwargs, "imdbid"),
            )
            .await?),
        "_async_get_info_by_tmdbid" => {
            let meta = meta(kwargs.get("meta"));
            opt(api
                .get_info_by_tmdbid(i(kwargs, "tmdbid").unwrap(), mtype(kwargs), meta.as_ref())
                .await?)
        }
        other => panic!("未支持的模块方法 {other}"),
    })
}

fn fanart_media(value: &Value) -> FanartMedia {
    FanartMedia {
        media_type: media_type_of(value.get("type")),
        title: s(value, "title").map(str::to_owned),
        year: s(value, "year").map(str::to_owned),
        tmdb_id: i(value, "tmdb_id"),
        tvdb_id: i(value, "tvdb_id"),
        poster_path: s(value, "poster_path").map(str::to_owned),
        backdrop_path: s(value, "backdrop_path").map(str::to_owned),
        logo_path: s(value, "logo_path").map(str::to_owned),
        logo_language: None,
    }
}

fn opt_str(value: Option<String>) -> Value {
    value.map_or(Value::Null, Value::String)
}

async fn run_fanart(client: &FanartClient, call: &Value) -> Value {
    let mut media = fanart_media(&call["media"]);
    match call["method"].as_str().unwrap() {
        "async_obtain_images" => {
            if !client.obtain_images(&mut media).await {
                return Value::Null;
            }
            json!({
                "poster_path": opt_str(media.poster_path),
                "backdrop_path": opt_str(media.backdrop_path),
                "logo_path": opt_str(media.logo_path),
                "logo_language": opt_str(media.logo_language),
            })
        }
        "obtain" => {
            let result = client
                .fanart_images(&media, i(call, "season"), Purpose::Display)
                .await;
            let (images, languages) = match result {
                Some(result) => (
                    Value::Object(
                        result
                            .images
                            .into_iter()
                            .map(|(k, v)| (k, Value::String(v)))
                            .collect(),
                    ),
                    Value::Object(
                        result
                            .languages
                            .into_iter()
                            .map(|(k, v)| (k, Value::String(v)))
                            .collect(),
                    ),
                ),
                None => (Value::Null, json!({})),
            };
            json!({"images": images, "languages": languages})
        }
        other => panic!("未支持的 Fanart 方法 {other}"),
    }
}

fn normalize_requests(requests: &[Value], fanart: bool) -> Vec<Value> {
    requests
        .iter()
        .map(|request| {
            let mut request = request.clone();
            if fanart
                && let Some(headers) = request.get_mut("headers").and_then(Value::as_object_mut)
            {
                headers.shift_remove("user-agent");
            }
            request
        })
        .collect()
}

#[allow(clippy::too_many_lines)]
async fn replay(group: &str) {
    let document = load(&format!("contracts/{group}/scenarios.json"));
    let units = load("contracts/tmdb/units.json");
    let fake_key = document["meta"]["fake_api_key"]
        .as_str()
        .unwrap()
        .to_owned();
    let materials = document["materials"].as_object().unwrap().clone();
    let converter = Arc::new(TableConverter::new(
        units["zhconv"].as_array().unwrap().iter().map(|item| {
            (
                item["text"].as_str().unwrap().to_owned(),
                item["value"].as_str().unwrap().to_owned(),
            )
        }),
    ));
    let harness = Harness {
        proxy: MockProxy::start(materials).await,
        converter,
        fake_key,
        constants: units["constants"].clone(),
    };
    let fanart = group == "fanart";
    let mut failures: Vec<String> = Vec::new();
    let scenarios = document["scenarios"].as_array().unwrap();
    for scenario in scenarios {
        let name = scenario["name"].as_str().unwrap();
        let settings = Settings::new(
            scenario.get("settings"),
            &harness.fake_key,
            &harness.proxy.url(),
        );
        let constants = &harness.constants;
        let cache = Arc::new(ResponseCache::new(
            usize::try_from(constants["cache_maxsize"].as_i64().unwrap()).unwrap(),
            seconds(constants["cache_ttl"].as_i64().unwrap()),
            seconds(constants["empty_result_cache_ttl"].as_i64().unwrap()),
        ));
        let fanart_client = FanartClient::new(
            settings.fanart.clone(),
            Arc::new(TlruCache::new(
                usize::try_from(constants["fanart_cache_maxsize"].as_i64().unwrap()).unwrap(),
            )),
            seconds(constants["cache_ttl"].as_i64().unwrap()),
        );
        let mut context = ScenarioContext {
            settings,
            cache,
            fanart: fanart_client,
        };
        let drops = usize::try_from(
            scenario
                .get("drop_connects")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        )
        .unwrap();
        harness
            .proxy
            .configure(scenario["routes"].as_array().unwrap(), drops);
        let mut results = Vec::new();
        for call in scenario["calls"].as_array().unwrap() {
            let result = match harness.run_call(&mut context, call).await {
                Ok(value) => json!({"value": value}),
                Err(err) => json!({"raises": err.python_class(), "message": err.to_string()}),
            };
            results.push(result);
        }
        let (requests, unmatched) = harness.proxy.take();
        if !unmatched.is_empty() {
            failures.push(format!("{name}: 未匹配的请求 {unmatched:?}"));
        }
        let expected_requests =
            normalize_requests(scenario["requests"].as_array().unwrap(), fanart);
        let actual_requests = normalize_requests(&requests, fanart);
        if dumps_default(&Value::Array(expected_requests.clone()))
            != dumps_default(&Value::Array(actual_requests.clone()))
        {
            failures.push(format!(
                "{name}: 请求不一致\n  期望：{}\n  实际：{}",
                dumps_default(&Value::Array(expected_requests)),
                dumps_default(&Value::Array(actual_requests))
            ));
        }
        let expected_results = scenario["results"].as_array().unwrap();
        for (index, (expected, actual)) in expected_results.iter().zip(&results).enumerate() {
            let mut expected = expected.clone();
            if name == "info_cn_title_from_alternative" {
                // 先用大陆的正式译名，别名排在后面（官方 d5a8267cb）；契约取的是别名“搏击会”。
                expected["value"]["title"] = json!("搏击俱乐部");
            }
            let (expected, actual) = (dumps_default(&expected), dumps_default(actual));
            if expected != actual {
                failures.push(format!(
                    "{name}: 第 {index} 个调用结果不一致\n  期望：{}\n  实际：{}",
                    truncate(&expected),
                    truncate(&actual)
                ));
            }
        }
        if expected_results.len() != results.len() {
            failures.push(format!("{name}: 调用数量不一致"));
        }
    }
    assert!(
        failures.is_empty(),
        "{} 个 {group} 场景不一致：\n{}",
        failures.len(),
        failures.join("\n")
    );
    assert_eq!(
        document["meta"]["count"].as_u64().unwrap(),
        u64::try_from(scenarios.len()).unwrap()
    );
}

fn truncate(text: &str) -> String {
    if text.chars().count() > 3000 {
        let head: String = text.chars().take(3000).collect();
        format!("{head}...")
    } else {
        text.to_owned()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tmdb_scenarios_match_python() {
    replay("tmdb").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fanart_scenarios_match_python() {
    replay("fanart").await;
}

/// 纯函数样例：搜索名称准备、名称比较、图片语言、IMDb 标识、年份范围、匹配计划、错误消息与常量。
#[test]
#[allow(clippy::too_many_lines)]
fn units_match_python() {
    use mp_media::tmdb::api::build_include_image_language;
    use mp_media::tmdb::client::{invalid_json_message, validate_json_response};
    use mp_media::tmdb::plan::{
        build_match_plan, compare_names, generate_year_range, normalize_imdb_id,
    };
    use mp_media::tmdb::{build_module_match_plan, prepare_search_names};

    let units = load("contracts/tmdb/units.json");
    let converter = TableConverter::new(units["zhconv"].as_array().unwrap().iter().map(|item| {
        (
            item["text"].as_str().unwrap().to_owned(),
            item["value"].as_str().unwrap().to_owned(),
        )
    }));
    let mut checked = 0usize;
    let mut check = |label: &str, expected: &Value, actual: Value| {
        assert_eq!(dumps_default(expected), dumps_default(&actual), "{label}");
        checked += 1;
    };

    for case in units["prepare_search_names"].as_array().unwrap() {
        let meta = meta(Some(&case["meta"])).unwrap();
        let names = prepare_search_names(&meta, &converter);
        check("prepare_search_names", &case["names"], json!(names));
    }
    for case in units["compare_names"].as_array().unwrap() {
        let tmdb_names = case.get("tmdb_names").filter(|value| !value.is_null());
        let matched = compare_names(case["file_name"].as_str().unwrap(), tmdb_names);
        check("compare_names", &case["matched"], json!(matched));
    }
    for case in units["include_image_language"].as_array().unwrap() {
        let value = build_include_image_language(
            case["tmdb_locale"].as_str().unwrap(),
            case["original_language"].as_str(),
        );
        check("include_image_language", &case["value"], json!(value));
    }
    for case in units["normalize_imdb_id"].as_array().unwrap() {
        let value = normalize_imdb_id(case["input"].as_str());
        check("normalize_imdb_id", &case["value"], json!(value));
    }
    for case in units["year_range"].as_array().unwrap() {
        let value = generate_year_range(case["year"].as_str()).unwrap();
        check("year_range", &case["value"], json!(value));
    }
    for case in units["match_plan"].as_array().unwrap() {
        let input = &case["input"];
        let steps = build_match_plan(
            media_type_of(input.get("mtype")).unwrap(),
            input["year"].as_str(),
            input["season_year"].as_str(),
            input["season_number"].as_i64(),
        )
        .unwrap();
        let steps: Vec<Value> = steps
            .iter()
            .map(|step| json!({"target": step.target.as_str(), "year": step.year}))
            .collect();
        check("match_plan", &case["steps"], json!(steps));
    }
    for case in units["module_match_plan"].as_array().unwrap() {
        let input = &case["input"];
        let meta = meta(Some(&input["meta"])).unwrap();
        let steps = build_module_match_plan(input["name"].as_str().unwrap(), &meta);
        let steps: Vec<Value> = steps
            .iter()
            .map(|step| {
                let mut out = Map::new();
                out.insert("name".into(), json!(step.name));
                if step.include_year {
                    out.insert("year".into(), json!(step.year));
                }
                if let Some(soft_year) = &step.soft_year {
                    out.insert("soft_year".into(), json!(soft_year));
                }
                if let Some(mtype) = step.mtype {
                    out.insert("mtype".into(), json!(media_type_value(mtype)));
                }
                if step.include_season {
                    out.insert("season_year".into(), json!(step.season_year));
                    out.insert("season_number".into(), json!(step.season_number));
                }
                if step.include_group_seasons {
                    out.insert("group_seasons".into(), json!([{"order": 1}]));
                }
                out.insert("multi".into(), json!(step.multi));
                Value::Object(out)
            })
            .collect();
        check("module_match_plan", &case["steps"], json!(steps));
    }
    for case in units["invalid_json_message"].as_array().unwrap() {
        let input = &case["input"];
        let headers: Vec<(String, String)> = input["headers"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
            .collect();
        let status = input["status"]
            .as_u64()
            .map(|status| u16::try_from(status).unwrap());
        let message = invalid_json_message(
            status,
            &headers,
            input["text"].as_str().unwrap_or(""),
            input["encoding_error"].as_bool().unwrap_or(false),
        );
        check("invalid_json_message", &case["message"], json!(message));
    }
    for case in units["validate_json_message"].as_array().unwrap() {
        let message = validate_json_response(&case["input"])
            .err()
            .map(|err| err.to_string());
        check("validate_json_message", &case["message"], json!(message));
    }
    let constants = &units["constants"];
    assert_eq!(
        constants["retry_backoff_seconds"],
        json!(mp_media::tmdb::client::RETRY_BACKOFF.as_secs())
    );
    assert_eq!(
        constants["request_timeout_seconds"],
        json!(mp_media::tmdb::client::REQUEST_TIMEOUT.as_secs())
    );
    assert_eq!(
        constants["normal_user_agent"],
        json!(mp_config::NORMAL_USER_AGENT)
    );
    let settings = mp_config::Settings::load_with(
        mp_config::Environment::new(Vec::<(String, String)>::new()),
        Vec::new(),
    );
    let settings = settings.expect("默认配置可以加载");
    // 官方新版把默认值由 30 分钟改为 2 小时，基线还是旧值。
    assert_eq!(settings.empty_result_cache_ttl, 7200);
    let conf = settings.conf();
    assert_eq!(constants["cache_maxsize"], json!(conf.tmdb));
    assert_eq!(constants["cache_ttl"], json!(conf.meta));
    assert_eq!(constants["fanart_cache_maxsize"], json!(conf.fanart));
    let expected_count = units["meta"]["count"].as_u64().unwrap();
    // zhconv 表不是逐条比较的样例
    let zhconv = u64::try_from(units["zhconv"].as_array().unwrap().len()).unwrap();
    assert_eq!(u64::try_from(checked).unwrap() + zhconv, expected_count);
}

/// 最小接线：从部署配置构造 TMDB 与 Fanart 客户端配置。
#[test]
fn clients_from_settings() {
    let env = mp_config::Environment::new(vec![
        ("TMDB_LOCALE".to_owned(), "en".to_owned()),
        ("TMDB_API_DOMAIN".to_owned(), "api.tmdb.org".to_owned()),
        ("FANART_LANG".to_owned(), "ja".to_owned()),
        ("PROXY_HOST".to_owned(), "http://127.0.0.1:7890".to_owned()),
    ]);
    let settings = mp_config::Settings::load_with(env, Vec::new()).expect("配置可以加载");
    let tmdb = TmdbConfig::from_settings(&settings, None);
    assert_eq!(tmdb.language, "en");
    assert_eq!(tmdb.tmdb_locale, "en");
    assert_eq!(tmdb.domain, "api.tmdb.org");
    assert_eq!(tmdb.api_key, settings.tmdb_api_key);
    assert_eq!(tmdb.proxy, mp_http::proxy_from_settings(&settings));
    assert!(tmdb.proxy.is_some());
    assert_eq!(
        TmdbConfig::from_settings(&settings, Some("zh-CN")).language,
        "zh-CN"
    );
    let fanart = FanartConfig::from_settings(&settings);
    assert_eq!(fanart.lang, "ja");
    assert_eq!(fanart.api_key, settings.fanart_api_key);
    assert_eq!(fanart.proxy, tmdb.proxy);
    let api = TmdbApi::from_settings(&settings, None);
    assert_eq!(api.client().config().domain, "api.tmdb.org");
    let _ = FanartClient::from_settings(&settings);
}
