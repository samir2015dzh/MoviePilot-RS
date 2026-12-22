//! `downloader_operation`：qBittorrent 的固定动作。

use std::io::Read as _;
use std::sync::Arc;

use mp_auth::lax::py_truthy;
use mp_downloader::config::DownloaderConf;
use mp_downloader::qbittorrent::{
    AddTorrent, ApiError, QbApi, Qbittorrent, TextOrList, TorrentContent,
};
use serde_json::{Value, json};

use super::{
    Arguments, Failure, Service, contract_errors, given, is_true, project, reject, text_of, window,
};
use crate::py;

const SERVICE: Service = Service {
    tool: "downloader_operation",
    label: "downloader",
    title: "下载器",
    provider: "qbittorrent",
    selector: "client",
};
/// 本地种子文件的大小上限。
const MAX_TORRENT_BYTES: u64 = 16 * 1024 * 1024;

impl From<ApiError> for Failure {
    fn from(error: ApiError) -> Self {
        Self::hidden(error.class_name())
    }
}

/// 执行一次动作；`connect` 按选中的配置给出客户端，未连接时会重连一次。
pub async fn call<C>(
    configs: &[DownloaderConf],
    connect: C,
    client: Option<&str>,
    action: &str,
    arguments: &Arguments,
) -> Value
where
    C: AsyncFnOnce(&DownloaderConf) -> Result<Arc<Qbittorrent>, Failure>,
{
    SERVICE.reply(run(configs, connect, client, action, arguments).await)
}

async fn run<C>(
    configs: &[DownloaderConf],
    connect: C,
    client: Option<&str>,
    action: &str,
    arguments: &Arguments,
) -> Result<Value, Failure>
where
    C: AsyncFnOnce(&DownloaderConf) -> Result<Arc<Qbittorrent>, Failure>,
{
    let contract = SERVICE.contract(action)?;
    let client = client.filter(|name| !name.is_empty());
    validate(action, contract, arguments)?;
    if action == "instances.list" {
        let instances = configs.iter().map(instance).collect();
        return Ok(SERVICE.envelope(&Value::Null, &Value::Null, contract, &instances));
    }
    if action == "capabilities.list" {
        let provider = match client {
            Some(_) => {
                let config = select(configs, client)?;
                Some(config.kind.as_deref().unwrap_or_default().to_lowercase())
            }
            None => None,
        };
        let actions =
            SERVICE.capabilities(provider.as_deref(), text_of(arguments, "action_name"))?;
        return Ok(SERVICE.envelope(&json!(client), &json!(provider), contract, &actions));
    }
    let config = select(configs, client)?;
    let provider = SERVICE.check_provider(config.kind.as_deref(), action)?;
    let connected = connect(config).await?;
    if connected.is_inactive() {
        connected.reconnect().await;
    }
    if connected.is_inactive() {
        return Err(SERVICE.inactive());
    }
    let result = dispatch(&connected, action, arguments).await?;
    let data = SERVICE.finish(contract, result, 0)?;
    Ok(SERVICE.envelope(&json!(config.name), &provider.into(), contract, &data))
}

fn instance(config: &DownloaderConf) -> Value {
    json!({
        "name": config.name,
        "provider": config.kind,
        "enabled": config.is_enabled(),
        "default": config.is_default(),
        "path_mapping_count": config.path_mapping.as_ref().map_or(0, Vec::len),
    })
}

/// 按名称选择启用的实例；省略名称时取唯一的默认实例或唯一实例。
fn select<'a>(
    configs: &'a [DownloaderConf],
    name: Option<&str>,
) -> Result<&'a DownloaderConf, Failure> {
    let enabled: Vec<&DownloaderConf> = configs.iter().filter(|c| c.is_enabled()).collect();
    if let Some(name) = name {
        return enabled
            .into_iter()
            .find(|config| config.name.as_deref() == Some(name))
            .ok_or_else(|| SERVICE.missing(name));
    }
    let defaults: Vec<&&DownloaderConf> = enabled.iter().filter(|c| c.is_default()).collect();
    match (enabled.as_slice(), defaults.as_slice()) {
        ([], _) => Err(SERVICE.none_enabled()),
        (_, [only]) => Ok(only),
        ([only], _) => Ok(only),
        _ => Err(SERVICE.ambiguous(enabled.iter().map(|config| config.name.as_deref()))),
    }
}

fn validate(action: &str, contract: &Value, arguments: &Arguments) -> Result<(), Failure> {
    let mut errors = contract_errors(contract, arguments);
    let selects_tasks = matches!(
        action,
        "tasks.start"
            | "tasks.stop"
            | "tasks.delete"
            | "tasks.recheck"
            | "tasks.reannounce"
            | "tasks.queue.move"
            | "tasks.force_start.set"
            | "tasks.tags.set"
    );
    if selects_tasks && is_true(arguments, "task_id") == is_true(arguments, "task_ids") {
        errors.push("task_id 与 task_ids 必须提供且只能选择一种".to_owned());
    }
    let any = |names: &[&str]| names.iter().any(|name| given(arguments, name).is_some());
    if action == "tasks.files.selection.set" {
        let ids = |name: &str| arguments.get(name).filter(|value| py_truthy(value));
        let (wanted, unwanted) = (ids("wanted_file_ids"), ids("unwanted_file_ids"));
        if wanted.is_none() && unwanted.is_none() {
            errors.push("wanted_file_ids 与 unwanted_file_ids 至少提供一项".to_owned());
        }
        if let (Some(Value::Array(wanted)), Some(Value::Array(unwanted))) = (wanted, unwanted)
            && wanted
                .iter()
                .chain(unwanted)
                .all(|id| id.is_i64() || id.is_u64())
            && wanted.iter().any(|id| unwanted.contains(id))
        {
            errors.push("同一文件不能同时出现在 wanted_file_ids 和 unwanted_file_ids".to_owned());
        }
    }
    let properties = [
        "upload_limit",
        "download_limit",
        "ratio_limit",
        "seeding_time_limit",
    ];
    if action == "tasks.properties.set" && !any(&properties) {
        errors.push("至少提供一个要修改的任务属性".to_owned());
    }
    if action == "session.speed_limits.set" && !any(&["download_limit", "upload_limit"]) {
        errors.push("至少提供 download_limit 或 upload_limit；清除限速请显式传 0".to_owned());
    }
    reject(&errors)
}

/// 一个或多个任务标识。
fn task_ids(arguments: &Arguments) -> Result<TextOrList, Failure> {
    let ids = arguments
        .get("task_ids")
        .or_else(|| arguments.get("task_id"))
        .and_then(TextOrList::from_value);
    let filled = |id: &String| !mp_config::py_strip(id).is_empty();
    match ids {
        Some(TextOrList::List(ids)) => {
            let ids: Vec<String> = ids.into_iter().filter(filled).collect();
            if ids.is_empty() {
                Err(Failure::value("task_ids 不能为空"))
            } else {
                Ok(TextOrList::List(ids))
            }
        }
        Some(TextOrList::Text(id)) if filled(&id) => Ok(TextOrList::Text(id)),
        _ => Err(Failure::value("必须提供 task_id 或 task_ids")),
    }
}

fn page(items: Vec<Value>, arguments: &Arguments) -> Result<Value, Failure> {
    let (offset, limit) = window(arguments)?;
    let total = items.len();
    let skipped = usize::try_from(offset).unwrap_or(usize::MAX);
    let shown = usize::try_from(limit).unwrap_or(usize::MAX);
    let items: Vec<Value> = items.into_iter().skip(skipped).take(shown).collect();
    Ok(json!({
        "total": total,
        "offset": offset,
        "limit": limit,
        "items": project(items.into(), 0),
    }))
}

async fn tasks_list(client: &Qbittorrent, arguments: &Arguments) -> Result<Value, Failure> {
    let ids = arguments
        .get("task_ids")
        .or_else(|| arguments.get("task_id"))
        .and_then(TextOrList::from_value);
    let tags = arguments.get("tags").and_then(TextOrList::from_value);
    let status = text_of(arguments, "status");
    let (tasks, failed) = client
        .get_torrents(ids.as_ref(), status, tags.as_ref())
        .await;
    if failed {
        return Err(Failure::operation("下载器任务查询失败"));
    }
    page(tasks, arguments)
}

async fn tags_get(client: &Qbittorrent, task_id: &str) -> Result<Value, Failure> {
    let (tasks, failed) = client.get_torrents(Some(&task_id.into()), None, None).await;
    let task = tasks
        .first()
        .filter(|_| !failed)
        .ok_or_else(|| Failure::operation("任务标签查询失败"))?;
    let tags = task.get("tags").filter(|tags| py_truthy(tags));
    Ok(tags
        .map(py::text)
        .unwrap_or_default()
        .split(',')
        .map(mp_config::py_strip)
        .filter(|tag| !tag.is_empty())
        .collect())
}

async fn select_files(
    client: &Qbittorrent,
    task_id: &str,
    arguments: &Arguments,
) -> Result<Value, Failure> {
    let ids = |name: &str| match arguments.get(name) {
        None => Ok(json!([])),
        Some(Value::Null) => Err(Failure::hidden("TypeError")),
        Some(ids) => Ok(ids.clone()),
    };
    let (wanted, unwanted) = (ids("wanted_file_ids")?, ids("unwanted_file_ids")?);
    let hash = Value::from(task_id);
    let mut done = true;
    for (ids, priority) in [(wanted, 1), (unwanted, 0)] {
        if ids.as_array().is_some_and(|ids| !ids.is_empty()) {
            done &= client.set_files(&hash, &ids, &priority.into()).await;
        }
    }
    Ok(done.into())
}

/// 读取本机种子文件。
///
/// 与 Python 版的有意差异：只读普通文件，限制大小，并且内容必须是 bencode 字典；Python 会把任意文件的内容发给下载器。
fn read_torrent(path: &str) -> Result<Vec<u8>, Failure> {
    let refuse = |error: &std::io::Error| {
        Failure::hidden(match error.kind() {
            std::io::ErrorKind::NotFound => "FileNotFoundError",
            std::io::ErrorKind::PermissionDenied => "PermissionError",
            _ => "OSError",
        })
    };
    let metadata = std::fs::metadata(path).map_err(|error| refuse(&error))?;
    if !metadata.is_file() || metadata.len() > MAX_TORRENT_BYTES {
        return Err(Failure::value("content 不是可读取的种子文件"));
    }
    let mut content = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(MAX_TORRENT_BYTES).read_to_end(&mut content))
        .map_err(|error| refuse(&error))?;
    if content.first() != Some(&b'd') || content.last() != Some(&b'e') {
        return Err(Failure::value("content 不是可读取的种子文件"));
    }
    Ok(content)
}

async fn add_direct(client: &Qbittorrent, arguments: &Arguments) -> Result<Value, Failure> {
    let content = text_of(arguments, "content").unwrap_or_default().to_owned();
    let content = if is_true(arguments, "torrent_file") {
        let read = tokio::task::spawn_blocking(move || read_torrent(&content)).await;
        TorrentContent::File(read.map_err(|_| Failure::hidden("RuntimeError"))??)
    } else {
        TorrentContent::Url(content)
    };
    let mut request = AddTorrent::new(content);
    request.is_paused = is_true(arguments, "paused").into();
    request.download_dir = text_of(arguments, "download_dir").map(str::to_owned);
    request.tag = arguments.get("tags").and_then(TextOrList::from_value);
    request.category = text_of(arguments, "category").map(str::to_owned);
    let (done, ids) = client.add_torrent(request).await;
    Ok(json!([done, ids]))
}

async fn queue_move(api: &QbApi, ids: &TextOrList, position: Option<&str>) -> Result<(), ApiError> {
    let ids = ids.to_value();
    match position {
        Some("top") => api.torrents_top_priority(&ids).await,
        Some("up") => api.torrents_increase_priority(&ids).await,
        Some("down") => api.torrents_decrease_priority(&ids).await,
        _ => api.torrents_bottom_priority(&ids).await,
    }
}

async fn change_task(client: &Qbittorrent, task_id: &str, arguments: &Arguments) -> bool {
    let number = |name: &str| arguments.get(name).and_then(Value::as_f64);
    client
        .change_torrent(
            task_id,
            number("upload_limit"),
            number("download_limit"),
            number("ratio_limit"),
            arguments.get("seeding_time_limit").and_then(Value::as_i64),
        )
        .await
}

fn strings(arguments: &Arguments, name: &str) -> Vec<String> {
    let items = arguments.get(name).and_then(Value::as_array);
    items.into_iter().flatten().map(py::text).collect()
}

/// 执行合同里的动作；参数已校验。
async fn dispatch(
    client: &Qbittorrent,
    action: &str,
    arguments: &Arguments,
) -> Result<Value, Failure> {
    let task_id = text_of(arguments, "task_id").unwrap_or_default();
    let api = || client.api().ok_or_else(|| SERVICE.inactive());
    Ok(match action {
        "tasks.list" => tasks_list(client, arguments).await?,
        "tasks.files" => {
            let files = client.get_files(task_id, 1, 0.0).await;
            page(files.unwrap_or_default(), arguments)?
        }
        "tasks.files.selection.set" => select_files(client, task_id, arguments).await?,
        "tasks.trackers" => json!(client.get_trackers(task_id).await),
        "tasks.tags.get" => tags_get(client, task_id).await?,
        "tasks.tags.set" => {
            let ids = task_ids(arguments)?;
            let tags = strings(arguments, "tags");
            client.set_torrents_tag(&ids, &tags).await.into()
        }
        "tasks.peers" => Value::Object(api()?.sync_torrent_peers(task_id).await?),
        "tasks.start" => client.start_torrents(&task_ids(arguments)?).await.into(),
        "tasks.stop" => client.stop_torrents(&task_ids(arguments)?).await.into(),
        "tasks.delete" => {
            let files = is_true(arguments, "delete_files");
            let ids = task_ids(arguments)?;
            client.delete_torrents(Some(files), &ids).await.into()
        }
        "tasks.recheck" => client.recheck_torrents(&task_ids(arguments)?).await.into(),
        "tasks.reannounce" => {
            let ids = task_ids(arguments)?.to_value();
            api()?.torrents_reannounce(&ids).await?;
            true.into()
        }
        "tasks.queue.move" => {
            let ids = task_ids(arguments)?;
            queue_move(&*api()?, &ids, text_of(arguments, "position")).await?;
            true.into()
        }
        "tasks.force_start.set" => {
            let ids = task_ids(arguments)?.to_value();
            let enabled = is_true(arguments, "enabled");
            api()?.torrents_set_force_start(&ids, enabled).await?;
            true.into()
        }
        "tasks.properties.set" => change_task(client, task_id, arguments).await.into(),
        "tasks.location.set" => {
            let location = text_of(arguments, "location").unwrap_or_default();
            client.set_torrent_location(task_id, location).await.into()
        }
        "tasks.category.set" => {
            let category = text_of(arguments, "category");
            client.set_torrent_category(task_id, category).await.into()
        }
        "tasks.trackers.update" => {
            let trackers = strings(arguments, "trackers");
            client.update_tracker(task_id, &trackers).await.into()
        }
        "tasks.add.direct" => add_direct(client, arguments).await?,
        "session.stats" => json!(client.transfer_info().await),
        "session.speed_limits.get" => {
            json!(client.get_speed_limit().await.map(
                |(download, upload)| json!({"download_limit": download, "upload_limit": upload})
            ))
        }
        "session.speed_limits.set" => {
            let limit = |name: &str| arguments.get(name).and_then(Value::as_f64);
            let (download, upload) = (limit("download_limit"), limit("upload_limit"));
            client.set_speed_limit(download, upload).await.into()
        }
        "session.content_layout" => client.get_content_layout().await?.unwrap_or_default(),
        other => return Err(Failure::value(format!("未知 downloader action: {other}"))),
    })
}
