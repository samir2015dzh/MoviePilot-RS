//! 回放 `contracts/emby/module.json`：用录制的应答驱动 [`EmbyModule`]，比对初始化结果、各步结果、认证拦截
//! 事件与发出的请求。

mod common;

use std::sync::{Arc, Mutex};

use common::{MockServer, assert_result, load_contract, opt_str, query_arg, source_arg, to_value};
use mp_mediaserver::MediaType;
use mp_mediaserver::emby::{
    AuthCredentials, AuthInterceptCredentials, ClientDeps, EmbyModule, ExistsQuery, ModuleDeps,
};
use serde_json::{Map, Value, json};

fn credentials(value: &Value) -> AuthCredentials {
    let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
    AuthCredentials {
        username: text("username"),
        password: text("password"),
        mfa_code: text("mfa_code"),
        code: text("code"),
        grant_type: text("grant_type").unwrap_or_else(|| "password".to_owned()),
        token: None,
        channel: None,
        service: None,
    }
}

fn exists_query(value: &Value) -> ExistsQuery {
    let args = value.as_object().unwrap();
    ExistsQuery {
        kind: MediaType::from_value(opt_str(args, "type").unwrap()).unwrap(),
        title: opt_str(args, "title").map(str::to_owned),
        year: opt_str(args, "year").map(str::to_owned),
        media_source: source_arg(args),
        media_id: opt_str(args, "media_id").map(str::to_owned),
    }
}

#[allow(clippy::too_many_lines)]
async fn call(module: &EmbyModule, name: &str, args: &Map<String, Value>) -> Value {
    let query = query_arg(args);
    let query = query.as_ref();
    let server = opt_str(args, "server");
    let result = |value: Value| json!({ "result": value });
    match name {
        "media_exists" => match module
            .media_exists(
                &exists_query(&args["mediainfo"]),
                opt_str(args, "itemid"),
                server,
                query,
                args.get("raise_on_query_failure")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            )
            .await
        {
            Ok(info) => result(to_value(&info)),
            Err(_) => json!({"raised": "MediaServerQueryError"}),
        },
        "media_statistic" => result(to_value(&module.media_statistic(server).await)),
        "mediaserver_librarys" => match module
            .mediaserver_librarys(
                server,
                opt_str(args, "username"),
                args.get("hidden").and_then(Value::as_bool).unwrap_or(false),
                query,
            )
            .await
        {
            Ok(libraries) => result(to_value(&libraries)),
            Err(err) => json!({"raised": err.class}),
        },
        "mediaserver_items" => {
            let limit = match args.get("limit") {
                None => Some(-1),
                Some(v) => v.as_i64(),
            };
            let start_index = match args.get("start_index") {
                None => Some(0),
                Some(v) => v.as_i64(),
            };
            match module.mediaserver_items(
                server,
                args["library_id"].clone(),
                start_index,
                limit,
                query.cloned(),
            ) {
                None => result(Value::Null),
                Some(cursor) => {
                    let (items, error) = cursor.collect_all().await;
                    let mut value = result(to_value(&items));
                    if let Some(err) = error {
                        value["raised"] = Value::String(err.class.to_owned());
                    }
                    value
                }
            }
        }
        "mediaserver_items_count" => result(json!(
            module
                .mediaserver_items_count(server, &args["library_id"])
                .await
        )),
        "mediaserver_iteminfo" => result(to_value(
            &module
                .mediaserver_iteminfo(server, opt_str(args, "item_id").unwrap(), query)
                .await,
        )),
        "mediaserver_tv_episodes" => result(to_value(
            &module
                .mediaserver_tv_episodes(server, &args["item_id"], query)
                .await,
        )),
        "mediaserver_playing" | "mediaserver_latest" => {
            let count = match args.get("count") {
                None => Some(20),
                Some(v) => v.as_i64(),
            };
            let username = opt_str(args, "username");
            let items = if name == "mediaserver_playing" {
                module
                    .mediaserver_playing(server, count, username, query)
                    .await
            } else {
                module
                    .mediaserver_latest(server, count, username, query)
                    .await
            };
            result(to_value(&items))
        }
        "mediaserver_season_episode_ids" => {
            let ids = module
                .mediaserver_season_episode_ids(
                    server,
                    &args["item_id"],
                    args["season"].as_i64().unwrap(),
                    query,
                )
                .await;
            result(ids.map_or(Value::Null, |ids| {
                Value::Object(
                    ids.into_iter()
                        .map(|(n, id)| (n.to_string(), Value::String(id)))
                        .collect(),
                )
            }))
        }
        "webhook_parser" => {
            let form = args.get("form").filter(|f| !f.is_null());
            match module
                .webhook_parser(form, args["args"].as_object().unwrap())
                .await
            {
                Ok(info) => result(to_value(&info)),
                Err(err) => json!({"raised": err.class}),
            }
        }
        "test" => result(to_value(&module.test().await)),
        "scheduler_job" => {
            module.scheduler_job().await;
            result(Value::Null)
        }
        "user_authenticate" => result(to_value(
            &module
                .user_authenticate(
                    &credentials(&args["credentials"]),
                    opt_str(args, "service_name"),
                )
                .await,
        )),
        other => panic!("未知调用 {other}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replay_module_scenarios() {
    let contract = load_contract("module.json");
    let scenarios = contract["scenarios"].as_array().unwrap();
    assert_eq!(
        scenarios.len(),
        usize::try_from(contract["meta"]["count"].as_u64().unwrap()).unwrap()
    );
    for scenario in scenarios {
        let id = scenario["id"].as_str().unwrap();
        let exchanges = scenario["exchanges"].as_array().unwrap();
        let server = MockServer::start(exchanges).await;
        let configs = server.substitute(&scenario["configs"]);
        let superuser = scenario["settings"]["SUPERUSER"]
            .as_str()
            .map(str::to_owned);
        let intercept: Vec<String> = scenario["intercept"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect();
        let events: Arc<Mutex<Vec<Value>>> = Arc::default();
        let recorded = Arc::clone(&events);
        let module = EmbyModule::new(ModuleDeps {
            config_reader: Arc::new(move || configs.clone()),
            superuser: Arc::new(move || superuser.clone()),
            auth_intercept: Arc::new(move |data: &AuthInterceptCredentials| {
                recorded
                    .lock()
                    .unwrap()
                    .push(json!({"type": "auth.intercept", "data": to_value(data)}));
                intercept
                    .contains(&data.service)
                    .then(|| AuthInterceptCredentials {
                        cancel: true,
                        ..data.clone()
                    })
            }),
            client: ClientDeps { trust_env: false },
        });
        let init = module.init_module().await;
        let names: Vec<Value> = module
            .get_instances()
            .into_iter()
            .map(|(name, _)| json!(name.unwrap_or_else(|| "None".to_owned())))
            .collect();
        let errors: Map<String, Value> = module
            .get_init_errors()
            .into_iter()
            .map(|(name, err)| (name.unwrap_or_else(|| "None".to_owned()), json!(err)))
            .collect();
        let mut init_value = json!({"instances": names, "errors": errors});
        if let Err(err) = init {
            init_value["raised"] = json!(err.class);
        }
        assert_result(id, 0, "init", &init_value, &scenario["init"]);
        for (index, step) in scenario["steps"].as_array().unwrap().iter().enumerate() {
            let name = step["call"].as_str().unwrap();
            let args = server.substitute(&step["args"]);
            events.lock().unwrap().clear();
            let mut actual = call(&module, name, args.as_object().unwrap()).await;
            if name == "user_authenticate" {
                actual["intercept_events"] = Value::Array(events.lock().unwrap().clone());
            }
            let mut expected = step.as_object().unwrap().clone();
            expected.remove("call");
            expected.remove("args");
            assert_result(
                id,
                index,
                name,
                &server.normalize(&actual),
                &Value::Object(expected),
            );
        }
        server.assert_requests(id, exchanges);
    }
}
