//! 订阅相关的下载与媒体库文件明细（Python `app/chain/subscribe/query.py` 的 `subscribe_files_info`）。
//!
//! 只读展示：远端元数据不可用时退回订阅自身的集数与身份，继续给出下载记录与媒体库条目。外部查询经
//! [`FileSources`] 端口进行，查询失败由实现记日志并按没有结果返回；这里的结果不参与缺集与完成判定。

use indexmap::IndexMap;
use mp_history::download_history::{get_by_media_identity, get_files_by_hash};
use mp_media::text::parse_py_int;
use mp_meta::{MediaType, MetaInfo, ParseOptions, parse_metainfo};
use mp_recognize::MediaInfo;
use mp_recognize::identity::{DOUBAN, TMDB, py_strip, resolve_explicit};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::chain::MediaRequest;
use crate::error::{SubscribeError, SubscribeResult};
use crate::lookup::BoxFuture;
use crate::meta::{build_subscribe_meta, resolve_subscribe_media_type};
use crate::model::SubscriptionSnapshot;
use crate::view::public_view;

/// 媒体库中的一个文件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryFile {
    /// 存储。
    pub storage: Option<String>,
    /// 路径。
    pub path: String,
}

/// 媒体服务器中的条目。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ServerMedia {
    /// 服务器名称。
    pub server: Option<String>,
    /// 服务器类型。
    pub server_type: Option<String>,
    /// 条目编号。
    pub item_id: Option<String>,
    /// 各季已有的集。
    pub seasons: IndexMap<i64, Vec<i64>>,
}

/// 文件明细的外部查询。
pub trait FileSources: Send + Sync {
    /// TMDB 某季（或剧集组某组）的分集。
    fn tmdb_episodes<'a>(
        &'a self,
        tmdb_id: i64,
        season: i64,
        episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Vec<Value>>;

    /// TMDB 图片地址。
    fn image_url(&self, path: Option<&str>) -> Option<String>;

    /// 识别媒体，可复用识别缓存。
    fn recognize<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        request: MediaRequest<'a>,
    ) -> BoxFuture<'a, Option<MediaInfo>>;

    /// 各媒体库目录中该媒体的文件。
    fn media_files<'a>(&'a self, media: &'a MediaInfo) -> BoxFuture<'a, Vec<LibraryFile>>;

    /// 已配置的媒体服务器。
    fn server_names(&self) -> Vec<String>;

    /// 媒体在指定服务器中的条目。
    fn media_exists<'a>(
        &'a self,
        media: &'a MediaInfo,
        server: &'a str,
    ) -> BoxFuture<'a, Option<ServerMedia>>;

    /// 一季的集号与条目编号。
    fn season_episode_ids<'a>(
        &'a self,
        server: &'a str,
        item_id: &'a str,
        season: i64,
    ) -> BoxFuture<'a, Vec<(i64, String)>>;
}

/// 一集的展示信息。
#[derive(Debug, Clone, Default)]
struct Episode {
    title: Option<String>,
    description: Option<String>,
    backdrop: Option<String>,
    download: Vec<Value>,
    library: Vec<LibraryEntry>,
}

#[derive(Debug, Clone)]
struct LibraryEntry {
    storage: Option<String>,
    file_path: Option<String>,
    server: Option<String>,
    server_type: Option<String>,
    item_id: Option<String>,
}

impl LibraryEntry {
    /// 是否为同一服务器的条目。
    fn is_server(&self, server: &str) -> bool {
        !server.is_empty() && self.server.as_deref() == Some(server)
    }
}

type Episodes = IndexMap<i64, Episode>;

impl Episode {
    fn titled(title: impl Into<String>) -> Self {
        Self {
            title: Some(title.into()),
            ..Self::default()
        }
    }

    fn to_json(&self) -> Value {
        let library: Vec<Value> = self
            .library
            .iter()
            .map(|entry| {
                json!({
                    "storage": entry.storage,
                    "file_path": entry.file_path,
                    "server": entry.server,
                    "server_type": entry.server_type,
                    "itemid": entry.item_id,
                })
            })
            .collect();
        json!({
            "title": self.title,
            "description": self.description,
            "backdrop": self.backdrop,
            "download": self.download,
            "library": library,
        })
    }
}

/// 没有可展示内容时的结果：订阅不存在、无权访问或类型无效。
#[must_use]
pub fn empty_info() -> Value {
    json!({"subscribe": null, "episodes": {}})
}

/// 订阅概览及按集号归组的下载与媒体库文件；电影归入第 0 集。标题或类型无效的订阅得到 [`empty_info`]。
///
/// # Errors
///
/// 数据库错误，或订阅的存储值不符合公开字段类型。
pub async fn files_info(
    pool: &PgPool,
    subscribe: &SubscriptionSnapshot,
    sources: &dyn FileSources,
    options: &ParseOptions,
) -> SubscribeResult<Value> {
    let kind = resolve_subscribe_media_type(subscribe.media_type.as_deref());
    let Some(mut meta) = valid_meta(subscribe, kind, options) else {
        return Ok(empty_info());
    };
    let view = FilesView {
        subscribe,
        is_tv: kind == Some(MediaType::Tv),
        sources,
        options,
    };
    let mut episodes = view.skeleton().await;
    view.append_downloads(pool, &mut episodes).await?;
    let media = view.media(&mut meta).await?;
    view.append_library(&media, &mut episodes).await;
    view.append_servers(&media, &mut episodes).await;
    let episodes: Map<String, Value> = episodes
        .iter()
        .map(|(number, episode)| (number.to_string(), episode.to_json()))
        .collect();
    Ok(json!({"subscribe": public_view(&subscribe.to_dict())?, "episodes": episodes}))
}

fn valid_meta(
    subscribe: &SubscriptionSnapshot,
    kind: Option<MediaType>,
    options: &ParseOptions,
) -> Option<MetaInfo> {
    if !py_strip(&subscribe.name).is_empty() && kind.is_some() {
        return build_subscribe_meta(subscribe, options).ok();
    }
    let or_blank = |text: &str| if text.is_empty() { "<空>" } else { text }.to_owned();
    tracing::warn!(
        "跳过无效订阅文件查询：id={}，标题={}，类型={}",
        subscribe.id,
        or_blank(&subscribe.name),
        or_blank(subscribe.media_type.as_deref().unwrap_or_default())
    );
    None
}

/// 十进制编号（Python `str.isdigit` 后 `int`）。
fn numeric(id: &str) -> Option<i64> {
    id.chars()
        .all(char::is_numeric)
        .then(|| parse_py_int(id))
        .flatten()
}

struct FilesView<'a> {
    subscribe: &'a SubscriptionSnapshot,
    is_tv: bool,
    sources: &'a dyn FileSources,
    options: &'a ParseOptions,
}

impl FilesView<'_> {
    fn season(&self) -> i64 {
        self.subscribe.season.unwrap_or(1)
    }

    /// 分集骨架：优先 TMDB 分集，没有结果时按订阅的起止集补齐。
    async fn skeleton(&self) -> Episodes {
        let subscribe = self.subscribe;
        let mut episodes = Episodes::new();
        if !self.is_tv {
            episodes.insert(0, Episode::titled(&subscribe.name));
            return episodes;
        }
        let tmdb_id = subscribe
            .media_id
            .as_deref()
            .filter(|_| subscribe.media_source.as_deref() == Some(TMDB))
            .and_then(numeric);
        if let Some(tmdb_id) = tmdb_id {
            let group = subscribe.episode_group.as_deref();
            let listed = self
                .sources
                .tmdb_episodes(tmdb_id, self.season(), group)
                .await;
            for info in &listed {
                let Some(number) = info["episode_number"].as_i64() else {
                    continue;
                };
                let text = |field: &str| info[field].as_str().map(str::to_owned);
                let episode = Episode {
                    title: text("name"),
                    description: text("overview"),
                    backdrop: self.sources.image_url(info["still_path"].as_str()),
                    ..Episode::default()
                };
                episodes.insert(number, episode);
            }
        }
        if episodes.is_empty() {
            let start = subscribe.start_episode.filter(|start| *start != 0);
            for number in start.unwrap_or(1)..=subscribe.total_episode.unwrap_or(0) {
                episodes.insert(number, Episode::titled(format!("第 {number} 集")));
            }
        }
        episodes
    }

    /// 文件路径对应的集；其他季或没有槽位时为 `None`。
    fn bucket<'e>(&self, episodes: &'e mut Episodes, path: &str) -> Option<&'e mut Episode> {
        if !self.is_tv {
            return episodes.get_mut(&0);
        }
        let meta = parse_metainfo(path, None, None, self.options);
        if meta.begin_season.is_some() && meta.begin_season != self.subscribe.season {
            return None;
        }
        episodes.get_mut(&meta.begin_episode.filter(|episode| *episode != 0)?)
    }

    /// 下载历史中尚未删除的文件。
    async fn append_downloads(
        &self,
        pool: &PgPool,
        episodes: &mut Episodes,
    ) -> SubscribeResult<()> {
        let (Some(source), Some(id)) = (
            self.subscribe.media_source.as_deref(),
            self.subscribe.media_id.as_deref(),
        ) else {
            return Ok(());
        };
        let history = |error: mp_history::HistoryError| SubscribeError::Download(error.to_string());
        let mut conn = pool.acquire().await?;
        let records = get_by_media_identity(&mut conn, source, id)
            .await
            .map_err(history)?;
        for record in records {
            let Some(hash) = record.download_hash.as_deref().filter(|h| !h.is_empty()) else {
                continue;
            };
            let files = get_files_by_hash(&mut conn, hash, Some(1))
                .await
                .map_err(history)?;
            for file in files {
                let Some(path) = file.filepath.as_deref().filter(|path| !path.is_empty()) else {
                    continue;
                };
                if let Some(episode) = self.bucket(episodes, path) {
                    episode.download.push(json!({
                        "torrent_title": record.torrent_name,
                        "site_name": record.torrent_site,
                        "downloader": file.downloader,
                        "hash": hash,
                        "file_path": file.fullpath,
                    }));
                }
            }
        }
        Ok(())
    }

    /// 用于匹配媒体库的媒体信息；识别失败时由订阅构造。
    async fn media(&self, meta: &mut MetaInfo) -> SubscribeResult<MediaInfo> {
        let subscribe = self.subscribe;
        let identity = resolve_explicit(
            subscribe.media_source.as_deref(),
            subscribe.media_id.as_deref(),
        );
        let kind = meta.media_type;
        let request = MediaRequest {
            mtype: Some(kind),
            media_source: identity.as_ref().map(|(source, _)| source.as_str()),
            media_id: identity.as_ref().map(|(_, id)| id.as_str()),
            episode_group: subscribe.episode_group.as_deref(),
        };
        if let Some(media) = self.sources.recognize(meta, request).await {
            return Ok(media);
        }
        tracing::warn!(
            "未识别到媒体信息，将使用订阅基础信息降级展示文件统计，标题：{}",
            subscribe.name
        );
        let mut fields = Map::new();
        if let Some((source, id)) = &identity {
            let native = match source.as_str() {
                TMDB => Some(("tmdb_id", numeric(id).map(Value::from))),
                "bangumi" => Some(("bangumi_id", numeric(id).map(Value::from))),
                "anilist" => Some(("anilist_id", numeric(id).map(Value::from))),
                DOUBAN => Some(("douban_id", Some(json!(id)))),
                "imdb" => Some(("imdb_id", Some(json!(id)))),
                _ => None,
            };
            if let Some((field, Some(value))) = native {
                fields.insert(field.into(), value);
            }
            fields.insert("media_source".into(), json!(source));
            fields.insert("media_id".into(), json!(id));
        }
        fields.insert("type".into(), kind.as_str().into());
        fields.insert("title".into(), json!(subscribe.name));
        fields.insert("year".into(), json!(subscribe.year));
        fields.insert("season".into(), json!(subscribe.season));
        MediaInfo::from_dict(&fields).map_err(|error| SubscribeError::Invalid(error.to_string()))
    }

    /// 本地媒体库里的文件。
    async fn append_library(&self, media: &MediaInfo, episodes: &mut Episodes) {
        for file in self.sources.media_files(media).await {
            if file.path.is_empty() {
                continue;
            }
            if let Some(episode) = self.bucket(episodes, &file.path) {
                episode.library.push(LibraryEntry {
                    storage: file.storage,
                    file_path: Some(file.path),
                    server: None,
                    server_type: None,
                    item_id: None,
                });
            }
        }
    }

    /// 媒体服务器里的条目，每个服务器每集至多一条。
    async fn append_servers(&self, media: &MediaInfo, episodes: &mut Episodes) {
        for name in self.sources.server_names() {
            let Some(found) = self.sources.media_exists(media, &name).await else {
                continue;
            };
            let filled = |text: Option<String>| text.filter(|text| !text.is_empty());
            let (server, server_type) = (filled(found.server), filled(found.server_type));
            if server.is_none() && server_type.is_none() {
                continue;
            }
            let server = server.unwrap_or(name);
            let entry = |item_id: Option<String>| LibraryEntry {
                storage: server_type.clone().or_else(|| Some(server.clone())),
                file_path: None,
                server: Some(server.clone()),
                server_type: server_type.clone(),
                item_id,
            };
            let numbers = if self.is_tv {
                found.seasons.get(&self.season()).cloned()
            } else {
                Some(vec![0])
            };
            let ids = match found.item_id.as_deref().filter(|_| self.is_tv) {
                Some(id) => {
                    self.sources
                        .season_episode_ids(&server, id, self.season())
                        .await
                }
                None => Vec::new(),
            };
            for number in numbers.unwrap_or_default() {
                let Some(episode) = episodes.get_mut(&number) else {
                    continue;
                };
                if episode.library.iter().any(|known| known.is_server(&server)) {
                    continue;
                }
                let own = ids.iter().find(|(episode, _)| *episode == number);
                let own = own.map(|(_, id)| id.clone()).filter(|id| !id.is_empty());
                episode
                    .library
                    .push(entry(own.or_else(|| found.item_id.clone())));
            }
        }
    }
}
