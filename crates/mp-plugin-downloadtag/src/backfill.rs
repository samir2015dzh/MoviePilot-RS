//! 补全下载器里已有任务的标签与分类（Python `_complemented_history`）。

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use mp_downloader::pyfmt::truthy;
use mp_downloader::qbittorrent::Qbittorrent;
use mp_history::download_history::{DownloadHistoryRow, get_by_hashes};
use mp_meta::MediaType;
use mp_plugin::{PluginContext, PluginResult};
use mp_recognize::identity::{TMDB, normalize_source};
use mp_site::domain::site_domain;
use serde_json::Value;
use tracing::{error, info, warn};

use crate::Shared;
use crate::config::Config;
use crate::titles::TitleCache;
use crate::torrent::{Change, apply, clean_unused, has_tag, system_tags, tags_of, text};

/// 一次查询多少个任务的下载历史。
const HISTORY_BATCH: usize = 200;
/// 每处理多少个任务让一让，不占满下载器。
const PAUSE_EVERY: usize = 100;
const PAUSE: Duration = Duration::from_millis(200);
/// 连续这么多个任务写入失败就不再处理这个下载器。
const FAILURE_LIMIT: usize = 5;
/// 支持多个站点的索引器，它的名字也算站点标签。
const JACKETT: &str = "JackettIndexers";

/// 从下载历史取到的信息（Python `_DownloadHistoryView`）。
#[derive(Debug, Clone, Default)]
struct View {
    site: Option<String>,
    /// TMDB 编号；其他来源不能区分动漫，不保留。
    tmdb_id: Option<String>,
    kind: Option<String>,
    title: Option<String>,
}

fn filled(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.is_empty())
}

impl View {
    fn from_row(row: DownloadHistoryRow) -> Self {
        let source = row.media_source.as_deref().and_then(normalize_source);
        let id = row
            .media_id
            .map(|id| mp_config::py_strip(&id).to_owned())
            .filter(|id| !id.is_empty() && id != "0");
        Self {
            tmdb_id: id.filter(|_| source.as_deref() == Some(TMDB)),
            site: filled(row.torrent_site),
            kind: filled(Some(row.media_type)),
            title: filled(Some(row.title)),
        }
    }
}

/// 一次补全的过程状态。
struct Run<'a> {
    ctx: &'a PluginContext,
    shared: &'a Shared,
    config: &'a Config,
    /// 站点标签的全部可能取值；读不到站点时为 `None`，这一次不处理站点标签。
    site_tags: Option<HashSet<String>>,
    /// 站点域名对应的名称。
    domains: HashMap<String, Option<String>>,
    /// TMDB 剧集的类型编号；查询失败时为 `None`。
    genres: HashMap<String, Option<Vec<i64>>>,
    titles: TitleCache,
    /// 历史信息与“大小加名称”的对应。没有下载历史的任务（辅种）与先添加的同名同大小任务共用一份，跨下载器有效。
    views: Vec<View>,
    originals: HashMap<(String, String), usize>,
}

/// 补全全部下载器。
pub(crate) async fn run(
    ctx: &PluginContext,
    shared: &Shared,
    config: &Config,
    clients: Vec<(String, std::sync::Arc<Qbittorrent>)>,
) -> PluginResult<()> {
    // 设置重新保存后会换新的插件对象，旧的一轮可能还没结束：同一时刻只跑一轮。
    let _running = shared.running.lock().await;
    if ctx.is_stopping() {
        return Ok(());
    }
    info!("开始补全任务的标签与分类");
    let site_tags = match shared.sites.names().await {
        Ok(names) => {
            let names = names.iter().map(String::as_str).chain([JACKETT]);
            Some(names.map(|name| config.site_tag_of(name)).collect())
        }
        Err(cause) => {
            warn!("读取站点失败，这一次不处理站点标签：{cause}");
            None
        }
    };
    let mut run = Run {
        ctx,
        shared,
        config,
        site_tags,
        domains: HashMap::new(),
        genres: HashMap::new(),
        titles: TitleCache::load(ctx).await?,
        views: Vec::new(),
        originals: HashMap::new(),
    };
    for (name, client) in &clients {
        let found = run.downloader(name, client).await;
        run.titles.save(ctx).await;
        if ctx.is_stopping() {
            info!("插件正在停止，补全提前结束");
            return Ok(());
        }
        if found && config.clean_tags {
            let titles = run.titles.owned(config);
            clean_unused(shared, config, name, client, &titles).await;
        }
    }
    info!("补全任务的标签与分类完成");
    Ok(())
}

impl Run<'_> {
    /// 处理一个下载器；查询不到任务时返回 `false`。
    async fn downloader(&mut self, name: &str, client: &Qbittorrent) -> bool {
        let (mut torrents, failed) = client.get_torrents(None, None, None).await;
        if failed || torrents.is_empty() {
            return false;
        }
        info!("下载器 {name} 共 {} 个任务", torrents.len());
        // 先添加的是原始任务，之后同名同大小的是辅种。
        torrents.sort_by_key(|torrent| torrent.get("added_on").and_then(Value::as_i64));
        let mut handled = 0_usize;
        let mut failures = 0_usize;
        for batch in torrents.chunks(HISTORY_BATCH) {
            let mut records = match self.records(batch).await {
                Ok(records) => records,
                Err(cause) => {
                    // 不能当作没有历史，那样会把原始任务认成辅种。
                    error!("读取下载历史失败，跳过 {} 个任务：{cause}", batch.len());
                    continue;
                }
            };
            for torrent in batch {
                if self.ctx.is_stopping() {
                    return true;
                }
                let hash = text(torrent, "hash");
                if hash.is_empty() {
                    continue;
                }
                handled += 1;
                if handled.is_multiple_of(PAUSE_EVERY) {
                    tokio::time::sleep(PAUSE).await;
                }
                let record = records.remove(&hash);
                let change = self.plan(client, torrent, &hash, record).await;
                if change.is_empty() {
                    continue;
                }
                let _writing = self.shared.writing.lock().await;
                if apply(client, name, &hash, &change, true).await {
                    failures = 0;
                    continue;
                }
                failures += 1;
                if failures >= FAILURE_LIMIT {
                    warn!("下载器 {name} 连续 {failures} 个任务写入失败，这一次不再处理");
                    return true;
                }
            }
        }
        true
    }

    async fn records(
        &self,
        batch: &[Value],
    ) -> Result<HashMap<String, DownloadHistoryRow>, mp_history::HistoryError> {
        let hashes: Vec<String> = batch.iter().map(|torrent| text(torrent, "hash")).collect();
        let mut conn = self.shared.pool.acquire().await?;
        let rows = get_by_hashes(&mut conn, &hashes, None).await?;
        Ok(rows
            .into_iter()
            .filter_map(|row| Some((row.download_hash.clone()?, row)))
            .collect())
    }

    /// 任务对应的历史信息在 `views` 里的位置。
    fn view(&mut self, torrent: &Value, record: Option<DownloadHistoryRow>) -> usize {
        let size = torrent.get("size").filter(|size| truthy(size));
        let name = text(torrent, "name");
        let key = size
            .filter(|_| !name.is_empty())
            .map(|size| (size.to_string(), name));
        let Some(record) = record else {
            if let Some(&index) = key.as_ref().and_then(|key| self.originals.get(key)) {
                // 辅种的站点必定不同，要重新识别；剧名、类型与原始任务共用。
                self.views[index].site = None;
                return index;
            }
            self.views.push(View::default());
            return self.views.len() - 1;
        };
        self.views.push(View::from_row(record));
        let index = self.views.len() - 1;
        if let Some(key) = key {
            self.originals.insert(key, index);
        }
        index
    }

    /// 决定一个任务要改什么。
    async fn plan(
        &mut self,
        client: &Qbittorrent,
        torrent: &Value,
        hash: &str,
        record: Option<DownloadHistoryRow>,
    ) -> Change {
        let config = self.config;
        let tags = tags_of(torrent);
        let index = self.view(torrent, record);
        let tagged = self
            .site_tags
            .as_ref()
            .is_none_or(|known| tags.iter().any(|tag| known.contains(tag)));
        if tagged {
            // 已有任意站点的标签，不再添加。
            self.views[index].site = None;
        } else if self.views[index].site.is_none() {
            self.views[index].site = self.site_from_trackers(client, hash).await;
        }
        if self.views[index].title.is_none() && config.media_tag && config.recognize {
            let resource = text(torrent, "name");
            if !resource.is_empty() {
                self.views[index].title = self
                    .titles
                    .title(self.ctx, self.shared, config, &resource, &tags)
                    .await;
            }
        }
        let view = self.views[index].clone();
        let mut change = Change::default();
        let site = view.site.as_deref().filter(|_| config.site_tag);
        let title = view.title.as_deref().filter(|_| config.media_tag);
        let wanted: Vec<(&str, String)> = site
            .map(|site| (site, config.site_tag_of(site)))
            .into_iter()
            .chain(title.map(|title| (title, config.media_tag_of(title))))
            .collect();
        let system = system_tags(self.shared);
        for (bare, tag) in &wanted {
            if !has_tag(&tags, tag) && !change.add.contains(tag) {
                change.add.push(tag.clone());
            }
            // 配置了前缀时，不带前缀的同名标签是旧形式，换成新形式。
            let old = tags.iter().any(|known| known == bare)
                && !wanted.iter().any(|(_, tag)| tag == bare)
                && !system.iter().any(|known| known == bare);
            if old && !change.remove.iter().any(|known| known == bare) {
                change.remove.push((*bare).to_owned());
            }
        }
        if config.category && text(torrent, "category").is_empty() {
            change.category = self.category(&view).await;
        }
        change
    }

    /// 按 Tracker 地址识别站点；地址里有 passkey，不能写进日志。
    async fn site_from_trackers(&mut self, client: &Qbittorrent, hash: &str) -> Option<String> {
        let trackers = match client.api()?.torrents_trackers(hash).await {
            Ok(trackers) => trackers,
            Err(cause) => {
                warn!("查询任务 {hash} 的 Tracker 失败：{cause}");
                return None;
            }
        };
        for tracker in &trackers {
            // DHT 等特殊条目的层级是负数或空文本。
            let real = tracker.get("tier").and_then(Value::as_i64);
            let url = text(tracker, "url");
            if real.is_none_or(|tier| tier < 0) || url.is_empty() {
                continue;
            }
            let mapped = self
                .config
                .trackers
                .iter()
                .find(|(key, _)| url.contains(key));
            let domain = match mapped {
                Some((_, domain)) => domain.clone(),
                None => match site_domain(Some(&url)) {
                    Ok(domain) => domain,
                    Err(_) => continue,
                },
            };
            if let Some(site) = self.site_of(&domain).await {
                return Some(site);
            }
        }
        None
    }

    async fn site_of(&mut self, domain: &str) -> Option<String> {
        if let Some(site) = self.domains.get(domain) {
            return site.clone();
        }
        let site = match self.shared.sites.name_of(domain).await {
            Ok(site) => site,
            Err(cause) => {
                // Tracker 的网络位置可能带账号，不写进日志。
                warn!("查询 Tracker 对应的站点失败：{cause}");
                None
            }
        };
        self.domains.insert(domain.to_owned(), site.clone());
        site
    }

    /// 任务应有的分类；类型不明，或者需要区分动漫而 TMDB 查询失败时不设置。
    async fn category(&mut self, view: &View) -> Option<String> {
        let kind = MediaType::from_zh(view.kind.as_deref()?)?;
        if kind != MediaType::Tv {
            return category_of(self.config, kind, &[], &[]);
        }
        let anime = (self.shared.settings)().anime_genres;
        let Some(id) = view.tmdb_id.as_deref() else {
            return category_of(self.config, kind, &[], &anime);
        };
        if !self.genres.contains_key(id) {
            let genres = match self.shared.media.tv_genres(id).await {
                Ok(genres) => Some(genres.unwrap_or_default()),
                Err(cause) => {
                    warn!("查询 TMDB {id} 的类型失败，暂不设置分类：{cause}");
                    None
                }
            };
            self.genres.insert(id.to_owned(), genres);
        }
        let genres = self.genres.get(id)?.as_ref()?;
        category_of(self.config, kind, genres, &anime)
    }
}

/// 媒体类型对应的分类名；不是电影也不是电视剧时没有分类。
pub(crate) fn category_of(
    config: &Config,
    kind: MediaType,
    genres: &[i64],
    anime: &[i64],
) -> Option<String> {
    match kind {
        MediaType::Movie => Some(config.category_movie.clone()),
        MediaType::Tv if genres.iter().any(|genre| anime.contains(genre)) => {
            Some(config.category_anime.clone())
        }
        MediaType::Tv => Some(config.category_tv.clone()),
        MediaType::Collection | MediaType::Unknown => None,
    }
}
