//! 回放 `contracts/emby/scenarios.json`：用录制的应答驱动 [`Emby`]，比对发出的请求、初始化状态与各步结果。

mod common;

use std::path::PathBuf;
use std::sync::Arc;

use common::{
    MockServer, assert_result, load_contract, opt_str, query_arg, response_value, source_arg,
    str_or_int, to_value,
};
use mp_mediaserver::emby::{ClientDeps, Emby};
use mp_mediaserver::model::seasons_value;
use mp_mediaserver::{MediaType, RefreshMediaItem};
use serde_json::{Map, Value, json};

fn refresh_items(value: &Value) -> Vec<RefreshMediaItem> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|item| RefreshMediaItem {
            title: item.get("title").and_then(Value::as_str).map(str::to_owned),
            year: common::str_or_int(item.get("year")),
            kind: item
                .get("type")
                .and_then(Value::as_str)
                .and_then(MediaType::from_value),
            category: item
                .get("category")
                .and_then(Value::as_str)
                .map(str::to_owned),
            target_path: item
                .get("target_path")
                .and_then(Value::as_str)
                .map(PathBuf::from),
        })
        .collect()
}

/// 调用一步，返回 `{"result": ...}`、`{"raised": ...}` 或两者（生成器）。
#[allow(clippy::too_many_lines)]
async fn call(client: &Arc<Emby>, name: &str, args: &Map<String, Value>) -> Value {
    let query = query_arg(args);
    let query = query.as_ref();
    let result = |value: Value| json!({ "result": value });
    let raised = |class: &str| json!({ "raised": class });
    match name {
        "is_inactive" => result(json!(client.is_inactive())),
        "reconnect" => {
            client.reconnect().await;
            result(Value::Null)
        }
        "get_user" => result(
            client
                .get_user(opt_str(args, "user_name"))
                .await
                .unwrap_or(Value::Null),
        ),
        "get_server_id" => result(json!(client.get_server_id().await)),
        "get_user_count" => result(json!(client.get_user_count().await)),
        "get_medias_count" => result(to_value(&client.get_medias_count().await)),
        "get_emby_virtual_folders" => result(json!(client.get_emby_virtual_folders().await)),
        "get_user_library_folders" => result(json!(client.get_user_library_folders().await)),
        "get_librarys" => match client
            .get_librarys(
                opt_str(args, "username"),
                args.get("hidden").and_then(Value::as_bool).unwrap_or(false),
                query,
            )
            .await
        {
            Ok(libraries) => result(to_value(&libraries)),
            Err(err) => raised(err.class),
        },
        "get_items_count" => result(json!(
            client
                .get_items_count(
                    &args["parent"],
                    opt_str(args, "include_item_types").unwrap_or("Movie,Series"),
                )
                .await
        )),
        "authenticate" => result(json!(
            client
                .authenticate(
                    opt_str(args, "username").unwrap(),
                    opt_str(args, "password").unwrap()
                )
                .await
        )),
        "get_movies" => result(to_value(
            &client
                .get_movies(
                    opt_str(args, "title"),
                    str_or_int(args.get("year")).as_ref(),
                    source_arg(args),
                    opt_str(args, "media_id"),
                    query,
                )
                .await,
        )),
        "get_tv_episodes" => {
            let (item_id, seasons) = client
                .get_tv_episodes(
                    opt_str(args, "item_id"),
                    opt_str(args, "title"),
                    str_or_int(args.get("year")).as_ref(),
                    source_arg(args),
                    opt_str(args, "media_id"),
                    args.get("season").and_then(Value::as_i64),
                    query,
                )
                .await;
            result(json!([item_id, seasons.as_ref().map(seasons_value)]))
        }
        "get_season_episode_ids" => {
            let ids = client
                .get_season_episode_ids(
                    opt_str(args, "item_id").unwrap(),
                    args["season"].as_i64().unwrap(),
                    query,
                )
                .await;
            result(Value::Object(
                ids.into_iter()
                    .map(|(n, id)| (n.to_string(), Value::String(id)))
                    .collect(),
            ))
        }
        "get_iteminfo" => result(to_value(
            &client
                .get_iteminfo(opt_str(args, "itemid").unwrap(), query)
                .await,
        )),
        "get_items" => {
            let limit = match args.get("limit") {
                None => Some(-1),
                Some(v) => v.as_i64(),
            };
            let start_index = match args.get("start_index") {
                None => Some(0),
                Some(v) => v.as_i64(),
            };
            let cursor =
                client.get_items(args["parent"].clone(), start_index, limit, query.cloned());
            let (items, error) = cursor.collect_all().await;
            let mut value = result(to_value(&items));
            if let Some(err) = error {
                value["raised"] = Value::String(err.class.to_owned());
            }
            value
        }
        "get_resume" | "get_latest" => {
            let num = match args.get("num") {
                None => Some(if name == "get_resume" { 12 } else { 20 }),
                Some(v) => v.as_i64(),
            };
            let username = opt_str(args, "username");
            let items = if name == "get_resume" {
                client.get_resume(num, username, query).await
            } else {
                client.get_latest(num, username, query).await
            };
            result(to_value(&items))
        }
        "get_remote_image_by_id" => result(json!(
            client
                .get_remote_image_by_id(
                    opt_str(args, "item_id").unwrap(),
                    opt_str(args, "image_type").unwrap()
                )
                .await
        )),
        "generate_external_image_link" => result(json!(
            client
                .generate_external_image_link(
                    opt_str(args, "item_id").unwrap(),
                    opt_str(args, "image_type").unwrap()
                )
                .await
        )),
        "get_backdrop_url" => result(json!(client.get_backdrop_url(
            opt_str(args, "item_id").unwrap(),
            opt_str(args, "image_tag").unwrap(),
            args.get("remote").and_then(Value::as_bool).unwrap_or(false),
        ))),
        "refresh_root_library" => result(json!(client.refresh_root_library().await)),
        "refresh_library_by_items" => {
            match client
                .refresh_library_by_items(&refresh_items(&args["items"]))
                .await
            {
                Ok(done) => result(json!(done)),
                Err(err) => raised(err.class),
            }
        }
        "get_webhook_message" => {
            let form = args.get("form").filter(|f| !f.is_null());
            let empty = Map::new();
            let webhook_args = args["args"].as_object().unwrap_or(&empty);
            match client.get_webhook_message(form, webhook_args).await {
                Ok(info) => result(to_value(&info)),
                Err(err) => raised(err.class),
            }
        }
        "get_data" => match client.get_data(opt_str(args, "url").unwrap()).await {
            Ok(response) => result(response_value(response.as_ref())),
            Err(err) => raised(err.class),
        },
        "post_data" => {
            let headers = args.get("headers").and_then(Value::as_object).map(|h| {
                h.iter()
                    .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
                    .collect()
            });
            match client
                .post_data(
                    opt_str(args, "url").unwrap(),
                    opt_str(args, "data"),
                    headers,
                )
                .await
            {
                Ok(response) => result(response_value(response.as_ref())),
                Err(err) => raised(err.class),
            }
        }
        other => panic!("未知调用 {other}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replay_client_scenarios() {
    let contract = load_contract("scenarios.json");
    let scenarios = contract["scenarios"].as_array().unwrap();
    assert_eq!(
        scenarios.len(),
        usize::try_from(contract["meta"]["count"].as_u64().unwrap()).unwrap()
    );
    for scenario in scenarios {
        let id = scenario["id"].as_str().unwrap();
        let exchanges = scenario["exchanges"].as_array().unwrap();
        let server = MockServer::start(exchanges).await;
        let config = server.substitute(&scenario["config"]);
        let sync_libraries = scenario["sync_libraries"].as_array().map(|items| {
            items
                .iter()
                .map(|v| v.as_str().unwrap().to_owned())
                .collect()
        });
        let superuser = scenario["settings"]["SUPERUSER"]
            .as_str()
            .map(str::to_owned);
        let client = Emby::new(
            config.as_object(),
            sync_libraries,
            superuser,
            ClientDeps { trust_env: false },
        )
        .await
        .unwrap_or_else(|e| panic!("场景 {id} 初始化失败：{e}"));
        let client = Arc::new(client);
        let init = json!({
            "user": client.user(),
            "folders": client.folders(),
            "serverid": client.serverid(),
        });
        assert_result(id, 0, "init", &server.normalize(&init), &scenario["init"]);
        for (index, step) in scenario["steps"].as_array().unwrap().iter().enumerate() {
            let name = step["call"].as_str().unwrap();
            let args = server.substitute(&step["args"]);
            let actual = call(&client, name, args.as_object().unwrap()).await;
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
