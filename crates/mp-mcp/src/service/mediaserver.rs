//! `mediaserver_operation`：Emby 的固定动作。

use std::path::PathBuf;
use std::sync::Arc;

use mp_auth::lax::py_truthy;
use mp_mediaserver::config::MediaServerConf;
use mp_mediaserver::emby::Emby;
use mp_mediaserver::pyval::PyErr;
use mp_mediaserver::{
    MediaServerField, MediaServerQueryOptions, MediaType, RefreshMediaItem, StrOrInt,
};
use serde::Serialize;
use serde_json::{Value, json};

use super::{Arguments, Failure, Service, contract_errors, given, reject, text_of, window};
use crate::py;

const SERVICE: Service = Service {
    tool: "mediaserver_operation",
    label: "media server",
    title: "媒体服务器",
    provider: "emby",
    selector: "server",
};
const COUNTED_TYPES: &str = "Movie,Series";

impl From<PyErr> for Failure {
    fn from(error: PyErr) -> Self {
        Self::exception(error.class, error.message)
    }
}

/// 执行一次动作；`connect` 按选中的配置给出客户端，不可用时会重连一次。
pub async fn call<C>(
    configs: &[MediaServerConf],
    connect: C,
    server: Option<&str>,
    action: &str,
    arguments: &Arguments,
) -> Value
where
    C: AsyncFnOnce(&MediaServerConf) -> Result<Arc<Emby>, Failure>,
{
    SERVICE.reply(run(configs, connect, server, action, arguments).await)
}

async fn run<C>(
    configs: &[MediaServerConf],
    connect: C,
    server: Option<&str>,
    action: &str,
    arguments: &Arguments,
) -> Result<Value, Failure>
where
    C: AsyncFnOnce(&MediaServerConf) -> Result<Arc<Emby>, Failure>,
{
    let contract = SERVICE.contract(action)?;
    let server = server.filter(|name| !name.is_empty());
    let query = validate(action, contract, arguments)?;
    if action == "instances.list" {
        let instances = configs.iter().map(instance).collect();
        return Ok(SERVICE.envelope(&Value::Null, &Value::Null, contract, &instances));
    }
    if action == "capabilities.list" {
        let provider = match server {
            Some(_) => {
                let config = select(configs, server)?;
                Some(config.kind.as_deref().unwrap_or_default().to_lowercase())
            }
            None => None,
        };
        let actions =
            SERVICE.capabilities(provider.as_deref(), text_of(arguments, "action_name"))?;
        return Ok(SERVICE.envelope(&json!(server), &json!(provider), contract, &actions));
    }
    let config = select(configs, server)?;
    let provider = SERVICE.check_provider(config.kind.as_deref(), action)?;
    let connected = connect(config).await?;
    if connected.is_inactive() {
        connected.reconnect().await;
    }
    if connected.is_inactive() {
        return Err(SERVICE.inactive());
    }
    let result = dispatch(&connected, action, arguments, query).await?;
    let data = SERVICE.finish(contract, result, 0)?;
    Ok(SERVICE.envelope(&json!(config.name), &provider.into(), contract, &data))
}

fn instance(config: &MediaServerConf) -> Value {
    json!({
        "name": config.name,
        "provider": config.kind,
        "enabled": config.is_enabled(),
        "sync_library_count": config.sync_libraries.as_ref().map_or(0, Vec::len),
    })
}

/// 按名称选择启用的实例；省略名称时只接受唯一实例。
fn select<'a>(
    configs: &'a [MediaServerConf],
    name: Option<&str>,
) -> Result<&'a MediaServerConf, Failure> {
    let enabled: Vec<&MediaServerConf> = configs.iter().filter(|c| c.is_enabled()).collect();
    if let Some(name) = name {
        return enabled
            .into_iter()
            .find(|config| config.name.as_deref() == Some(name))
            .ok_or_else(|| SERVICE.missing(name));
    }
    match enabled.as_slice() {
        [] => Err(SERVICE.none_enabled()),
        [only] => Ok(only),
        _ => Err(SERVICE.ambiguous(enabled.iter().map(|config| config.name.as_deref()))),
    }
}

fn validate(
    action: &str,
    contract: &Value,
    arguments: &Arguments,
) -> Result<Option<MediaServerQueryOptions>, Failure> {
    let mut errors = contract_errors(contract, arguments);
    let has = |name: &str| arguments.get(name).is_some_and(py_truthy);
    if matches!(action, "items.list" | "items.count") && !has("parent") {
        errors.push(format!("{action} 必须提供 parent"));
    }
    if action == "items.season_episodes" && !has("item_id") && !has("title") {
        errors.push("item_id 与 title 至少提供一项".to_owned());
    }
    if action == "metadata.refresh"
        && let Some(Value::Array(items)) = arguments.get("items")
    {
        for (index, item) in items.iter().enumerate() {
            if let Value::Object(item) = item {
                refresh_errors(index, item, &mut errors);
            }
        }
    }
    reject(&errors)?;
    given(arguments, "query").map(query_options).transpose()
}

fn refresh_errors(index: usize, item: &Arguments, errors: &mut Vec<String>) {
    const FIELDS: [&str; 5] = ["title", "year", "type", "category", "target_path"];
    let mut unknown: Vec<&str> = item
        .keys()
        .map(String::as_str)
        .filter(|name| !FIELDS.contains(name))
        .collect();
    if !unknown.is_empty() {
        unknown.sort_unstable();
        errors.push(format!("items[{index}] 未知字段: {}", unknown.join(", ")));
    }
    if given(item, "type").is_some_and(|kind| kind != "电影" && kind != "电视剧") {
        errors.push(format!("items[{index}].type 仅支持: 电影、电视剧"));
    }
    for name in ["title", "category", "target_path"] {
        if given(item, name).is_some_and(|value| !value.is_string()) {
            errors.push(format!("items[{index}].{name} 必须是 string"));
        }
    }
    let is_year = |year: &Value| year.is_string() || year.is_i64() || year.is_u64();
    if given(item, "year").is_some_and(|year| !is_year(year)) {
        errors.push(format!("items[{index}].year 必须是 string|integer"));
    }
}

/// `MediaServerQueryOptions.model_validate`；说明文字用固定说法，不照搬 pydantic 的多行英文。
fn query_options(value: &Value) -> Result<MediaServerQueryOptions, Failure> {
    let invalid = |message: &str| Failure::exception("ValidationError", message);
    let map = value
        .as_object()
        .filter(|map| map.keys().all(|key| key == "fields"))
        .ok_or_else(|| invalid("query 只接受 fields 字段"))?;
    let fields = match map.get("fields") {
        None | Some(Value::Null) => None,
        Some(Value::Array(fields)) => Some(
            fields
                .iter()
                .map(|field| field.as_str().and_then(MediaServerField::from_value))
                .collect::<Option<_>>()
                .ok_or_else(|| invalid("query.fields 含有不支持的内容组"))?,
        ),
        Some(_) => return Err(invalid("query.fields 必须是内容组列表")),
    };
    Ok(MediaServerQueryOptions { fields })
}

fn refresh_item(item: &Value) -> Result<RefreshMediaItem, Failure> {
    let text = |name: &str| item[name].as_str().map(str::to_owned);
    Ok(RefreshMediaItem {
        title: text("title"),
        year: StrOrInt::validate(&item["year"])?,
        kind: item["type"].as_str().and_then(MediaType::from_value),
        category: text("category"),
        target_path: text("target_path").map(PathBuf::from),
    })
}

fn value(result: impl Serialize) -> Result<Value, Failure> {
    serde_json::to_value(result).map_err(|_| Failure::hidden("TypeError"))
}

/// 执行合同里的动作；参数已校验。
async fn dispatch(
    client: &Arc<Emby>,
    action: &str,
    arguments: &Arguments,
    query: Option<MediaServerQueryOptions>,
) -> Result<Value, Failure> {
    let given = |name: &str| arguments.get(name).cloned().unwrap_or_default();
    let title = text_of(arguments, "title");
    let username = text_of(arguments, "username");
    let year = || StrOrInt::validate(&given("year"));
    match action {
        "server.statistics" => value(client.get_medias_count().await),
        "server.users.count" => value(client.get_user_count().await),
        "server.user.library_folders" => Ok(client.get_user_library_folders().await.into()),
        "libraries.list" => {
            let hidden = given("hidden") == true;
            value(
                client
                    .get_librarys(username, hidden, query.as_ref())
                    .await?,
            )
        }
        "items.list" => {
            let (offset, limit) = window(arguments)?;
            let cursor = client.get_items(given("parent"), Some(offset), Some(limit), query);
            let (items, error) = cursor.collect_all().await;
            if let Some(error) = error {
                return Err(error.into());
            }
            let items = super::project(value(items)?, 0);
            Ok(json!({"offset": offset, "limit": limit, "items": items}))
        }
        "items.count" => value(
            client
                .get_items_count(&given("parent"), COUNTED_TYPES)
                .await,
        ),
        "items.detail" => {
            let id = py::text(&given("item_id"));
            value(client.get_iteminfo(&id, query.as_ref()).await)
        }
        "items.movies.search" => {
            let year = year()?;
            value(
                client
                    .get_movies(title, year.as_ref(), None, None, query.as_ref())
                    .await,
            )
        }
        "items.season_episodes" => {
            let year = year()?;
            let (id, seasons) = client
                .get_tv_episodes(
                    text_of(arguments, "item_id"),
                    title,
                    year.as_ref(),
                    None,
                    None,
                    given("season").as_i64(),
                    query.as_ref(),
                )
                .await;
            let seasons = seasons.as_ref().map(mp_mediaserver::model::seasons_value);
            Ok(json!([id, seasons]))
        }
        "activity.latest" => {
            let (_, limit) = window(arguments)?;
            let items = client.get_latest(Some(limit), username, query.as_ref());
            value(items.await)
        }
        "activity.resume" => {
            let (_, limit) = window(arguments)?;
            let items = client.get_resume(Some(limit), username, query.as_ref());
            value(items.await)
        }
        "playback.sessions" => Ok(client.get_sessions().await?),
        "library.scan" => Ok(client.refresh_root_library().await.into()),
        "metadata.refresh" => {
            let items = given("items");
            let items = items.as_array().map_or(&[][..], Vec::as_slice);
            let items: Vec<RefreshMediaItem> =
                items.iter().map(refresh_item).collect::<Result<_, _>>()?;
            Ok(client.refresh_library_by_items(&items).await?.into())
        }
        other => Err(Failure::value(format!("未知 media server action: {other}"))),
    }
}
