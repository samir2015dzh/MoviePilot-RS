//! 下载任务查询与控制（Python `app/application/download/tasks.py` 的 `DownloadTaskService`、
//! `DownloadTaskMutationService`）。

use mp_downloader::DownloaderTorrent;
use mp_downloader::qbittorrent::UpdateTorrent;
use mp_naming::DirectoryHelper;
use serde_json::{Map, Value, json};

use crate::history::DownloadHistoryLookup;
use crate::runtime::DownloaderRuntime;
use crate::validation::validate_torrent_hash;

fn text(value: Option<&String>) -> Value {
    value.map_or(Value::Null, |v| Value::String(v.clone()))
}

/// `DownloadTaskService.downloading`：下载中任务，补上下载历史的媒体摘要、站点与用户归属。
pub async fn downloading(
    runtime: &DownloaderRuntime,
    history: &dyn DownloadHistoryLookup,
    name: Option<&str>,
) -> Result<Vec<DownloaderTorrent>, String> {
    let mut torrents = runtime
        .list_torrents(Some("downloading"), None, name, false)
        .await
        .unwrap_or_default();
    if torrents.is_empty() {
        return Ok(torrents);
    }
    let hashes: Vec<String> = torrents
        .iter()
        .filter_map(|t| t.hash.clone().filter(|h| !h.is_empty()))
        .collect();
    let histories = history.get_by_hashes(&hashes).await?;
    for torrent in &mut torrents {
        let Some(hash) = torrent.hash.as_deref().filter(|h| !h.is_empty()) else {
            continue;
        };
        let Some(found) = histories
            .iter()
            .find(|h| h.row.download_hash.as_deref() == Some(hash))
        else {
            continue;
        };
        let row = &found.row;
        let mut media = Map::new();
        media.insert("type".into(), Value::String(row.media_type.clone()));
        media.insert("title".into(), Value::String(row.title.clone()));
        media.insert("season".into(), text(row.seasons.as_ref()));
        media.insert("episode".into(), text(row.episodes.as_ref()));
        media.insert("image".into(), text(row.poster.as_ref()));
        media.insert("poster".into(), text(row.poster.as_ref()));
        media.insert("backdrop".into(), text(row.image.as_ref()));
        media.insert("media_source".into(), text(row.media_source.as_ref()));
        media.insert("media_id".into(), text(row.media_id.as_ref()));
        torrent.media = Some(Value::Object(media));
        torrent.site_name.clone_from(&row.torrent_site);
        torrent.userid.clone_from(&row.userid);
        torrent.username.clone_from(&row.username);
    }
    Ok(torrents)
}

/// `DownloadTaskService.set_downloading`：`start`/`stop` 单个任务，其余操作为 `false`。
pub async fn set_downloading(
    runtime: &DownloaderRuntime,
    hash: &str,
    operation: &str,
    name: Option<&str>,
) -> bool {
    let hashs = [hash.to_owned()];
    let result = match operation {
        "start" => runtime.start_torrents(&hashs, name).await,
        "stop" => runtime.stop_torrents(&hashs, name).await,
        _ => return false,
    };
    result.unwrap_or(false)
}

/// `DownloadTaskService.remove_downloading`：删除单个任务（连同文件）。
pub async fn remove_downloading(
    runtime: &DownloaderRuntime,
    hash: &str,
    name: Option<&str>,
) -> bool {
    runtime
        .remove_torrents(&[hash.to_owned()], true, name)
        .await
        .unwrap_or(false)
}

/// `DownloadTaskUpdateRequest`（已通过请求校验）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TaskUpdate {
    /// `start`/`stop`
    pub action: Option<String>,
    /// 标签
    pub tags: Option<Vec<String>>,
    /// 下载器
    pub downloader: Option<String>,
    /// 下载限速（KB/s）
    pub download_limit: Option<f64>,
    /// 上传限速（KB/s）
    pub upload_limit: Option<f64>,
    /// Tracker
    pub trackers: Option<Vec<String>>,
    /// 保存路径
    pub save_path: Option<String>,
    /// 分类
    pub category: Option<String>,
    /// 分享率限制
    pub ratio_limit: Option<f64>,
    /// 做种时间限制（分钟）
    pub seeding_time_limit: Option<i64>,
}

/// `_normalize_list`：去空白并丢弃空项。
fn normalize_list(values: Option<&Vec<String>>) -> Option<Vec<String>> {
    values.map(|values| {
        values
            .iter()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .collect()
    })
}

fn result(operation: &str, success: bool, message: &str) -> Value {
    json!({ "operation": operation, "success": success, "message": message })
}

/// `DownloadTaskMutationService.update`：校验并执行启停、标签、限速、Tracker 与保存位置修改，返回
/// `DownloadTaskUpdateData`；`Err` 为 Python `ValueError` 的文案。
pub async fn update_task(
    runtime: &DownloaderRuntime,
    directories: &DirectoryHelper,
    hash: &str,
    request: &TaskUpdate,
) -> Result<Value, String> {
    validate_torrent_hash(hash)?;
    let action = request.action.as_deref();
    if action.is_some_and(|a| a != "start" && a != "stop") {
        return Err("action 只支持 start 或 stop".to_owned());
    }
    let tags = normalize_list(request.tags.as_ref());
    let trackers = normalize_list(request.trackers.as_ref());
    let advanced = request.download_limit.is_some()
        || request.upload_limit.is_some()
        || trackers.as_ref().is_some_and(|t| !t.is_empty())
        || request.save_path.is_some()
        || request.category.is_some()
        || request.ratio_limit.is_some()
        || request.seeding_time_limit.is_some();
    if action.is_none() && tags.as_ref().is_none_or(Vec::is_empty) && !advanced {
        return Err("至少需要指定一个要更新的字段".to_owned());
    }
    let mut resolved = request.downloader.clone().filter(|d| !d.is_empty());
    if resolved.is_none() {
        let torrents = runtime
            .list_torrents(None, Some(&[hash.to_owned()]), None, true)
            .await
            .unwrap_or_default();
        resolved = torrents.into_iter().next().and_then(|t| t.downloader);
    }
    let Some(downloader) = resolved.filter(|d| !d.is_empty()) else {
        return Err("未找到下载任务或下载器不可用".to_owned());
    };
    let save_path = match &request.save_path {
        Some(path) => Some(directories.validate_download_save_path(path)?),
        None => None,
    };
    let mut results = Vec::new();
    if let Some(tags) = tags.as_ref().filter(|t| !t.is_empty()) {
        let success = runtime
            .set_torrents_tag(&[hash.to_owned()], tags, Some(&downloader))
            .await
            .unwrap_or(false);
        let message = if success {
            format!("成功设置标签：{}", tags.join(", "))
        } else {
            "设置标签失败".to_owned()
        };
        results.push(result("tags", success, &message));
    }
    if let Some(action) = action {
        let success = set_downloading(runtime, hash, action, Some(&downloader)).await;
        let name = if action == "start" {
            "开始"
        } else {
            "暂停"
        };
        let message = if success {
            format!("成功{name}下载任务")
        } else {
            format!("{name}下载任务失败")
        };
        results.push(result(action, success, &message));
    }
    if advanced {
        let update = UpdateTorrent {
            download_limit: request.download_limit,
            upload_limit: request.upload_limit,
            tracker_list: trackers,
            save_path,
            category: request.category.clone(),
            ratio_limit: request.ratio_limit,
            seeding_time_limit: request.seeding_time_limit,
        };
        if let Some(outcome) = runtime
            .update_torrent(hash, Some(&downloader), &update)
            .await
        {
            let items = [
                ("limits", "限速/做种策略", outcome.limits),
                ("trackers", "Tracker", outcome.trackers),
                ("save_path", "保存目录", outcome.save_path),
                ("category", "分类", outcome.category),
            ];
            for (operation, label, success) in items {
                let Some(success) = success else {
                    continue;
                };
                let message = if success {
                    format!("{label}修改成功")
                } else {
                    format!("{label}修改失败或下载器不支持")
                };
                results.push(result(operation, success, &message));
            }
        }
    }
    Ok(json!({ "hash": hash, "downloader": downloader, "results": results }))
}
