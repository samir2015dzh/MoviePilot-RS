//! 媒体库条目同步（Python `MediaServerChain.sync`）与按服务器登记的周期任务参数。
//!
//! 一轮同步：先删除已停用或移除的服务器的条目，统计各服务器选中媒体库的条目总数，再逐库写入，每台服务器写完后
//! 删除本轮没有更新的条目。读取媒体库中途失败时整个任务失败并保留旧条目。剧集的季集查询失败按没有分集写入
//! （模块层把失败压平为空列表，与 Python 相同）。

use std::sync::Arc;

use mp_mediaserver::{
    MediaServerConf, MediaServerField, MediaServerItem, MediaServerLibrary,
    MediaServerQueryOptions, SeasonEpisodes, StrOrInt,
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tracing::{debug, info, warn};

use crate::chain::MediaServerChain;
use crate::runtime::MediaServerRuntime;
use crate::store::{MediaServerItemStore, SyncItem};

/// 同步的宿主：停止标志与进度。
pub trait SyncHost: Send + Sync {
    /// 系统正在停止。
    fn stopped(&self) -> bool;

    /// 汇报进度（百分比、文案、统计）。
    fn progress(&self, value: f64, text: &str, data: Option<Map<String, Value>>);
}

/// 同步失败。
#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    /// 读取媒体库失败。
    #[error("{0}")]
    Read(String),
    /// 写条目缓存失败。
    #[error("写媒体服务器条目缓存失败：{0}")]
    Store(#[from] sqlx::Error),
}

/// 生成本轮同步时间的时钟。
pub type SyncClock = Arc<dyn Fn() -> String + Send + Sync>;

/// 媒体库同步。
#[derive(Clone)]
pub struct LibrarySync {
    runtime: MediaServerRuntime,
    chain: MediaServerChain,
    store: MediaServerItemStore,
    clock: SyncClock,
}

/// 一台服务器选中的媒体库与各自的条目总数（没有取到时为 `None`）。
struct Selected {
    libraries: Vec<(MediaServerLibrary, Option<i64>)>,
}

/// 全局进度。
struct Totals {
    servers: usize,
    media: Option<i64>,
    finished: i64,
}

#[allow(clippy::cast_precision_loss)]
fn ratio(part: i64, total: i64) -> f64 {
    part as f64 / total as f64
}

#[allow(clippy::cast_precision_loss)]
fn count(value: usize) -> f64 {
    value as f64
}

impl Totals {
    /// 按媒体数量计算的百分比；总数未知或为 0 时按 `fallback`（已完成的服务器份额）计算。统计之后又有新条目时
    /// 可能超过 100（Python 只在部分进度上封顶）。
    fn uncapped_percent(&self, fallback: f64) -> f64 {
        match self.media.filter(|total| *total != 0) {
            Some(total) => ratio(self.finished, total) * 100.0,
            None => fallback / count(self.servers) * 100.0,
        }
    }

    /// 封顶的 [`Self::uncapped_percent`]。
    fn percent(&self, fallback: f64) -> f64 {
        self.uncapped_percent(fallback).min(100.0)
    }

    fn data(&self, finished: usize, current: Option<&str>) -> Map<String, Value> {
        let mut data = Map::new();
        data.insert("total".into(), json!(self.servers));
        data.insert("finished".into(), json!(finished));
        if let Some(current) = current {
            data.insert("current".into(), json!(current));
        }
        data
    }

    fn with_media(&self, mut data: Map<String, Value>) -> Map<String, Value> {
        data.insert("media_total".into(), json!(self.media));
        data.insert("media_finished".into(), json!(self.finished));
        data
    }
}

/// 正在同步的媒体库在进度里的位置。
struct Position<'a> {
    server: &'a str,
    server_index: usize,
    library_name: Option<&'a String>,
    library_index: usize,
    library_total: usize,
    media_total: Option<i64>,
}

impl Position<'_> {
    fn data(&self, totals: &Totals, libraries_finished: usize, synced: i64) -> Map<String, Value> {
        let mut data = totals.data(self.server_index - 1, Some(self.server));
        data.insert("library_total".into(), json!(self.library_total));
        data.insert("library_finished".into(), json!(libraries_finished));
        data.insert("current_library".into(), json!(self.library_name));
        data.insert("library_media_total".into(), json!(self.media_total));
        data.insert("library_media_finished".into(), json!(synced));
        totals.with_media(data)
    }

    /// 本服务器内完成 `libraries` 个媒体库时的服务器份额。
    fn share(&self, libraries: f64) -> f64 {
        count(self.server_index - 1) + libraries / count(self.library_total)
    }
}

/// `_normalize_item_type`：各服务器的条目类型归一为电影或电视剧。
#[must_use]
pub fn normalize_item_type(item_type: Option<&str>) -> &'static str {
    match item_type.unwrap_or_default().trim().to_lowercase().as_str() {
        "电视剧" | "tv" | "series" | "show" => "电视剧",
        _ => "电影",
    }
}

/// 媒体服务器上的音乐条目：Rust 版不同步，已有的行留着不清理。
fn is_music(item_type: Option<&str>) -> bool {
    matches!(
        item_type.unwrap_or_default().trim().to_lowercase().as_str(),
        "音乐" | "music" | "musicalbum" | "artist" | "album" | "track" | "audio" | "song"
    )
}

fn name_text(name: Option<&String>) -> &str {
    name.map_or("None", String::as_str)
}

fn sync_query() -> MediaServerQueryOptions {
    MediaServerQueryOptions::with_only([
        MediaServerField::Library,
        MediaServerField::OriginalTitle,
        MediaServerField::Year,
        MediaServerField::Identity,
        MediaServerField::Path,
    ])
}

/// 媒体库是否在同步范围内：未限定、含 `all` 或列出了编号。
fn library_selected(selected: &[String], id: Option<&StrOrInt>) -> bool {
    let id = id.map_or_else(|| "None".to_owned(), ToString::to_string);
    selected.is_empty() || selected.iter().any(|item| item == "all" || *item == id)
}

fn local_now() -> String {
    jiff::Timestamp::now()
        .to_zoned_datetime(jiff::tz::TimeZone::system())
        .strftime("%Y-%m-%d %H:%M:%S%.6f")
        .to_string()
}

impl LibrarySync {
    /// 组合，同步时间取本地时钟。
    #[must_use]
    pub fn new(
        runtime: MediaServerRuntime,
        chain: MediaServerChain,
        store: MediaServerItemStore,
    ) -> Self {
        Self {
            runtime,
            chain,
            store,
            clock: Arc::new(local_now),
        }
    }

    /// 换用指定的同步时间来源。
    #[must_use]
    pub fn with_clock(mut self, clock: SyncClock) -> Self {
        self.clock = clock;
        self
    }

    /// 统计一台服务器选中的媒体库；没有媒体库时为 `None`。
    async fn select(&self, name: &str, conf: &MediaServerConf) -> Option<Selected> {
        info!("正在统计媒体服务器 {name} 的待同步媒体数量");
        let query =
            MediaServerQueryOptions::with_only([MediaServerField::Path, MediaServerField::Counts]);
        let libraries = self
            .chain
            .librarys(name, None, true, Some(&query))
            .await
            .filter(|libraries| !libraries.is_empty())?;
        let selected = conf.sync_libraries.as_deref().unwrap_or_default();
        let mut out = Vec::new();
        for library in libraries {
            if !library_selected(selected, library.id.as_ref()) {
                continue;
            }
            let total = match (&library.id, library.item_count) {
                (Some(id), None) => {
                    let total = self.chain.items_count(name, &id.to_value()).await;
                    if total.is_none() {
                        warn!(
                            "未获取到 {name} 媒体库 {} 的媒体总数，同步进度将按媒体库完成度计算",
                            name_text(library.name.as_ref())
                        );
                    }
                    total
                }
                (None, _) => None,
                (_, total) => total,
            };
            out.push((library, total));
        }
        Some(Selected { libraries: out })
    }

    /// 同步全部已启用（或 `server` 指定）的媒体服务器。
    ///
    /// # Errors
    ///
    /// 读取媒体库中途失败或数据库错误；已写入的条目保留，本服务器的陈旧条目不清理。
    pub async fn sync(&self, host: &dyn SyncHost, server: Option<&str>) -> Result<(), SyncError> {
        let configs = self.runtime.configs(true);
        if configs.is_empty() {
            host.progress(100.0, "未配置媒体服务器，跳过同步", None);
            return Ok(());
        }
        let _guard = self.runtime.sync_lock.lock().await;
        let enabled: Vec<(String, MediaServerConf)> = configs
            .into_iter()
            .filter(MediaServerConf::is_enabled)
            .filter_map(|conf| Some((conf.name.clone()?, conf)))
            .collect();
        let names: Vec<String> = enabled.iter().map(|(name, _)| name.clone()).collect();
        self.store.delete_excluded_servers(&names).await?;

        let server = server.filter(|s| !s.is_empty());
        let mut contexts = Vec::new();
        let mut media_total = Some(0);
        for (name, conf) in enabled {
            if server.is_some_and(|server| server != name) {
                continue;
            }
            let selected = self.select(&name, &conf).await;
            for (library, total) in selected.iter().flat_map(|s| &s.libraries) {
                if library.id.is_some() {
                    media_total = media_total.zip(*total).map(|(sum, total)| sum + total);
                }
            }
            contexts.push((name, selected));
        }
        let mut totals = Totals {
            servers: contexts.len(),
            media: media_total,
            finished: 0,
        };
        host.progress(
            0.0,
            &format!("开始同步媒体服务器，共 {} 个 ...", totals.servers),
            Some(totals.data(0, None)),
        );
        if contexts.is_empty() {
            let text = server.map_or_else(
                || "没有已启用的媒体服务器".to_owned(),
                |server| format!("媒体服务器 {server} 未启用或不存在"),
            );
            host.progress(100.0, &text, None);
            return Ok(());
        }
        for (index, (name, selected)) in contexts.iter().enumerate() {
            let index = index + 1;
            host.progress(
                totals.uncapped_percent(count(index - 1)),
                &format!("正在同步媒体服务器（{index}/{}）{name} ...", totals.servers),
                Some(totals.with_media(totals.data(index - 1, Some(name)))),
            );
            info!("开始同步媒体服务器 {name} 的数据 ...");
            let (value, text) = if let Some(selected) = selected {
                if !self
                    .sync_server(host, name, index, selected, &mut totals)
                    .await?
                    || host.stopped()
                {
                    return Ok(());
                }
                info!(
                    "媒体服务器 {name} 数据同步完成，累计同步数量：{}",
                    totals.finished
                );
                (
                    totals.percent(count(index)),
                    format!("媒体服务器（{index}/{}）{name} 同步完成", totals.servers),
                )
            } else {
                info!("没有获取到媒体服务器 {name} 的媒体库，跳过");
                (
                    totals.uncapped_percent(count(index)),
                    format!("媒体服务器 {name} 无可同步媒体库"),
                )
            };
            host.progress(
                value,
                &text,
                Some(totals.with_media(totals.data(index, None))),
            );
        }
        host.progress(100.0, "媒体服务器同步完成", None);
        Ok(())
    }

    /// 同步一台服务器并清理陈旧条目；系统停止时返回假。
    async fn sync_server(
        &self,
        host: &dyn SyncHost,
        server: &str,
        server_index: usize,
        selected: &Selected,
        totals: &mut Totals,
    ) -> Result<bool, SyncError> {
        let sync_time = (self.clock)();
        for (index, (library, media_total)) in selected.libraries.iter().enumerate() {
            let position = Position {
                server,
                server_index,
                library_name: library.name.as_ref(),
                library_index: index + 1,
                library_total: selected.libraries.len(),
                media_total: *media_total,
            };
            let library_name = name_text(library.name.as_ref());
            info!("正在同步 {server} 媒体库 {library_name} ...");
            let Some(id) = &library.id else {
                continue;
            };
            let mut items = self
                .chain
                .items(server, id.to_value(), Some(sync_query()))
                .ok_or_else(|| SyncError::Read(format!("媒体服务器 {server} 没有可用的连接")))?;
            let mut synced = 0;
            while let Some(item) = items.next().await {
                let item = item.map_err(|err| SyncError::Read(err.message))?;
                if host.stopped() {
                    return Ok(false);
                }
                let Some(item) = item
                    .filter(|item| item.item_id.as_ref().is_some_and(|id| !id.is_empty()))
                    .filter(|item| !is_music(item.item_type.as_deref()))
                else {
                    continue;
                };
                self.sync_item(server, &sync_time, item).await?;
                synced += 1;
                totals.finished += 1;
                let progress = media_total
                    .filter(|total| *total != 0)
                    .map_or(0.0, |total| ratio(synced, total).min(1.0));
                let text = match media_total {
                    Some(total) => {
                        format!("正在同步 {server} 媒体库 {library_name}（{synced}/{total}）")
                    }
                    None => format!("正在同步 {server} 媒体库 {library_name}"),
                };
                host.progress(
                    totals.percent(position.share(count(index) + progress)),
                    &text,
                    Some(position.data(totals, index, synced)),
                );
            }
            info!("{server} 媒体库 {library_name} 同步完成，共同步数量：{synced}");
            host.progress(
                totals.percent(position.share(count(position.library_index))),
                &format!(
                    "{server} 媒体库（{}/{}）{library_name} 同步完成",
                    position.library_index, position.library_total
                ),
                Some(position.data(totals, position.library_index, synced)),
            );
        }
        let stale = self.store.delete_stale(server, &sync_time).await?;
        info!("媒体服务器 {server} 清理陈旧数据完成，删除数量：{stale}");
        Ok(true)
    }

    async fn sync_item(
        &self,
        server: &str,
        sync_time: &str,
        item: MediaServerItem,
    ) -> Result<(), SyncError> {
        debug!("正在同步 {} ...", name_text(item.title.as_ref()));
        let item_type = normalize_item_type(item.item_type.as_deref());
        let mut seasons = Some(SeasonEpisodes::new());
        if item_type == "电视剧" {
            let query = MediaServerQueryOptions::with_only([]);
            let id = item.item_id.as_deref().unwrap_or_default();
            // 读不到时保留上次同步的季集：清空会让已经入库的剧集被当成缺失，重新下载。
            seasons = self
                .chain
                .episodes(server, id, Some(&query))
                .await
                .map(|found| {
                    found
                        .into_iter()
                        .filter_map(|season| {
                            Some((season.season?, season.episodes.unwrap_or_default()))
                        })
                        .collect()
                });
        }
        self.store
            .upsert(&SyncItem {
                server: server.to_owned(),
                item_type: item_type.to_owned(),
                seasons,
                sync_time: sync_time.to_owned(),
                item,
            })
            .await?;
        Ok(())
    }
}

/// 一台服务器的周期同步任务。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncSchedule {
    /// 任务标识：`mediaserver_sync_` 加名称散列的前 12 位，改名后换新标识。
    pub job_id: String,
    /// 任务名称。
    pub name: String,
    /// 媒体服务器名称。
    pub server: String,
    /// 间隔（小时，正数）。
    pub hours: i64,
}

/// `_build_mediaserver_sync_schedules`：已启用且间隔为正的服务器各一个任务；没有单独设置间隔时用默认值。
#[must_use]
pub fn sync_schedules(configs: &[MediaServerConf], default_hours: i64) -> Vec<SyncSchedule> {
    let mut schedules: Vec<SyncSchedule> = Vec::new();
    for conf in configs.iter().filter(|conf| conf.is_enabled()) {
        let Some(server) = conf.name.clone().filter(|name| !name.is_empty()) else {
            continue;
        };
        let hours = conf.sync_interval.unwrap_or(default_hours);
        let digest = hex::encode(Sha256::digest(server.as_bytes()));
        let job_id = format!("mediaserver_sync_{}", &digest[..12]);
        if hours <= 0 || schedules.iter().any(|s| s.job_id == job_id) {
            continue;
        }
        schedules.push(SyncSchedule {
            job_id,
            name: format!("同步媒体服务器 - {server}"),
            server,
            hours,
        });
    }
    schedules
}

#[cfg(test)]
mod tests {
    use super::is_music;

    #[test]
    fn music_items_are_not_movies() {
        for kind in ["MusicAlbum", " audio ", "音乐", "track"] {
            assert!(is_music(Some(kind)), "{kind}");
        }
        for kind in [Some("Movie"), Some("show"), Some("musicvideo"), None] {
            assert!(!is_music(kind), "{kind:?}");
        }
    }
}
