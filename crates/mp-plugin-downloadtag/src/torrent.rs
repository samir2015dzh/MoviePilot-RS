//! 单个任务的字段读取与写入。
//!
//! 本插件对下载器的全部写操作都在这里：[`apply`] 改一个任务的标签与分类，[`clean_unused`] 删没有任务使用的标签。

use std::collections::HashSet;

use mp_config::py_strip;
use mp_downloader::pyfmt::{py_str, truthy};
use mp_downloader::qbittorrent::module::TRANSFERRED_TAG;
use mp_downloader::qbittorrent::{Qbittorrent, TextOrList};
use serde_json::Value;
use tracing::{error, info, warn};

use crate::Shared;
use crate::config::Config;

/// 任务的一个文本字段，缺失或为空时是空串。
pub(crate) fn text(torrent: &Value, key: &str) -> String {
    torrent
        .get(key)
        .filter(|value| truthy(value))
        .map(py_str)
        .unwrap_or_default()
}

/// 以逗号分隔的标签，去掉空白与空项。
pub(crate) fn split_tags(tags: &str) -> Vec<String> {
    tags.split(',')
        .map(py_strip)
        .filter(|tag| !tag.is_empty())
        .map(str::to_owned)
        .collect()
}

/// 任务上的标签。
pub(crate) fn tags_of(torrent: &Value) -> Vec<String> {
    split_tags(&text(torrent, "tags"))
}

/// 任务是否已有某个标签。标签里有逗号时，qBittorrent 会拆成几个，要逐个比较。
pub(crate) fn has_tag(existing: &[String], tag: &str) -> bool {
    split_tags(tag).iter().all(|part| existing.contains(part))
}

/// 主程序自己用的标签，任何情况下都不移除。
pub(crate) fn system_tags(shared: &Shared) -> Vec<String> {
    let mut tags = split_tags(&(shared.settings)().torrent_tag);
    tags.push(TRANSFERRED_TAG.to_owned());
    tags
}

/// 对一个任务的修改。
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Change {
    /// 要添加的标签。
    pub(crate) add: Vec<String>,
    /// 添加成功后移除的旧形式标签。
    pub(crate) remove: Vec<String>,
    /// 任务没有分类时设置的分类。
    pub(crate) category: Option<String>,
}

impl Change {
    pub(crate) fn is_empty(&self) -> bool {
        self.add.is_empty() && self.remove.is_empty() && self.category.is_none()
    }
}

/// 设置分类会让 qBittorrent 移动文件时记日志。
pub(crate) fn note_moving(torrent: &Value, hash: &str) {
    if torrent.get("auto_tmm").is_some_and(truthy) {
        info!("任务 {hash} 开着自动种子管理，qBittorrent 会按新分类的保存路径移动文件");
    }
}

/// 写入一个任务；请求失败记日志，返回是否全部成功。
///
/// 先加新标签再移除旧标签，中途失败不会让任务丢标签。补全任务里 `recheck` 为真：扫描可能持续几分钟，设置分类前重新
/// 查一次任务，期间已经有了分类的不再改。
pub(crate) async fn apply(
    client: &Qbittorrent,
    downloader: &str,
    hash: &str,
    change: &Change,
    recheck: bool,
) -> bool {
    let ids = TextOrList::Text(hash.to_owned());
    if !change.add.is_empty() && !client.set_torrents_tag(&ids, &change.add).await {
        return false;
    }
    if !change.remove.is_empty() {
        let old = TextOrList::List(change.remove.clone());
        if !client.remove_torrents_tag(&ids, &old).await {
            return false;
        }
    }
    let mut category = change.category.as_deref();
    if category.is_some() && recheck {
        let (found, failed) = client.get_torrents(Some(&ids), None, None).await;
        if failed {
            return false;
        }
        match found.first() {
            Some(torrent) if text(torrent, "category").is_empty() => {
                note_moving(torrent, hash);
            }
            // 任务已经不在，或者期间有了分类。
            _ => category = None,
        }
    }
    if let Some(category) = category
        && !set_category(client, downloader, hash, category).await
    {
        return false;
    }
    info!(
        "下载器 {downloader} 任务 {hash}：标签 {}，移除 {}，分类 {}",
        change.add.join(","),
        change.remove.join(","),
        category.unwrap_or_default()
    );
    true
}

/// 设置分类；失败时多半是分类不存在，新建后再试一次。
async fn set_category(client: &Qbittorrent, downloader: &str, hash: &str, category: &str) -> bool {
    let Some(api) = client.api() else {
        return false;
    };
    let ids = Value::String(hash.to_owned());
    let Err(cause) = api.torrents_set_category(&ids, category).await else {
        return true;
    };
    warn!("下载器 {downloader} 任务 {hash} 设置分类 {category} 失败，新建分类后重试：{cause}");
    let retried = async {
        api.torrents_create_category(category).await?;
        api.torrents_set_category(&ids, category).await
    };
    match retried.await {
        Ok(()) => true,
        Err(cause) => {
            error!("下载器 {downloader} 任务 {hash} 设置分类 {category} 失败：{cause}");
            false
        }
    }
}

/// 删除没有任务使用、而且是本插件写法的标签。
///
/// qBittorrent 删除标签时会连带从任务上移除，所以只要有一处拿不准就放弃这一次：查询失败、没有任务、
/// 有任务没有标签字段、读不到已知站点与剧名。
pub(crate) async fn clean_unused(
    shared: &Shared,
    config: &Config,
    downloader: &str,
    client: &Qbittorrent,
    cached_titles: &HashSet<String>,
) {
    let Some(api) = client.api() else {
        return;
    };
    // 与打标签互斥：查完任务到删除之间，本插件不会再给任务加上这些标签。
    let _writing = shared.writing.lock().await;
    let all = match api.torrents_tags().await {
        Ok(tags) => tags,
        Err(cause) => {
            error!("下载器 {downloader} 查询标签失败：{cause}");
            return;
        }
    };
    if all.is_empty() {
        return;
    }
    let (torrents, failed) = client.get_torrents(None, None, None).await;
    if failed || torrents.is_empty() {
        warn!("下载器 {downloader} 查询不到任务，跳过清理标签");
        return;
    }
    let mut used = HashSet::new();
    for torrent in &torrents {
        let Some(tags) = torrent.get("tags").and_then(Value::as_str) else {
            warn!("下载器 {downloader} 有任务缺少标签信息，跳过清理标签");
            return;
        };
        used.extend(split_tags(tags));
    }
    let system = system_tags(shared);
    let unused: Vec<String> = all
        .iter()
        .filter_map(Value::as_str)
        .filter(|tag| !used.contains(*tag) && !system.iter().any(|known| known == tag))
        .map(str::to_owned)
        .collect();
    let owned = match owned_tags(shared, config, unused, cached_titles).await {
        Ok(owned) => owned,
        Err(cause) => {
            error!("读取站点与剧名失败，跳过清理标签：{cause}");
            return;
        }
    };
    if owned.is_empty() {
        return;
    }
    let listed = owned.join(",");
    if client
        .delete_torrents_tag(None, &TextOrList::List(owned))
        .await
    {
        info!("下载器 {downloader} 已删除未使用的标签：{listed}");
    }
}

/// 挑出本插件按当前配置会写的标签：前缀加已知站点名，或前缀加已知剧名，而且对应的开关打开。
async fn owned_tags(
    shared: &Shared,
    config: &Config,
    tags: Vec<String>,
    cached_titles: &HashSet<String>,
) -> Result<Vec<String>, String> {
    if tags.is_empty() {
        return Ok(tags);
    }
    let names = |on: bool, prefix: &str| -> Vec<String> {
        let names = tags.iter().filter(|_| on);
        names
            .filter_map(|tag| tag.strip_prefix(prefix))
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect()
    };
    let sites = names(config.site_tag, &config.site_prefix);
    let titles = names(config.media_tag, &config.media_prefix);
    let mut known_sites = HashSet::new();
    let mut known_titles = HashSet::new();
    if !sites.is_empty() {
        known_sites.extend(shared.sites.names().await?);
        let found: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT torrent_site FROM downloadhistory WHERE torrent_site = ANY($1)",
        )
        .bind(&sites)
        .fetch_all(&shared.pool)
        .await
        .map_err(|cause| cause.to_string())?;
        known_sites.extend(found);
    }
    if !titles.is_empty() {
        let found: Vec<String> =
            sqlx::query_scalar("SELECT DISTINCT title FROM downloadhistory WHERE title = ANY($1)")
                .bind(&titles)
                .fetch_all(&shared.pool)
                .await
                .map_err(|cause| cause.to_string())?;
        known_titles.extend(found);
    }
    let known = |on: bool, prefix: &str, tag: &str, names: &[&HashSet<String>]| {
        on && tag
            .strip_prefix(prefix)
            .is_some_and(|name| names.iter().any(|known| known.contains(name)))
    };
    Ok(tags
        .into_iter()
        .filter(|tag| {
            known(config.site_tag, &config.site_prefix, tag, &[&known_sites])
                || known(
                    config.media_tag,
                    &config.media_prefix,
                    tag,
                    &[&known_titles, cached_titles],
                )
        })
        .collect())
}
