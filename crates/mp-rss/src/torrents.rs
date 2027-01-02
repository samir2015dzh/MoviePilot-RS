//! 站点种子刷新与预识别缓存（Python `TorrentsChain` 与 `TorrentCacheRecognitionService`）。
//!
//! 缓存是 `TEMP_PATH/torrents` 下的 JSON 文件，键与 Python 相同；Python 的 pickle 内容读不出来时记日志并当作空缓存。
//! 网络请求与媒体识别期间不持有缓存锁，只在读取与合并时短暂持锁。

mod recognition;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Instant;

use md5::{Digest as _, Md5};
use mp_download::records::failure::{FailureContext, build_download_failure_fingerprint};
use mp_download::submission::context::{record_media, record_meta};
use mp_download::submission::{DownloadContext, TorrentInfo};
use mp_meta::{MediaType, MetaInfo, ParseOptions, parse_metainfo};
use mp_recognize::MediaInfo;
use mp_site_access::SiteAccess;
use mp_site_access::module::{SearchOutcome, rate_config, resource_ref};
use mp_site_access::protocol::{is_music_only_indexer, torrent_resource_identity};
use mp_torrent::pyurl::normalize_http_url;
use mp_torrent::transport::BoxFuture;
use mp_torrent::{InvalidTorrentCache, TorrentFileCache};
use serde::de::{Deserialize, Deserializer, Error as _, MapAccess, Visitor};
use serde_json::{Map, Value, json};

use crate::feed::RssItem;
use crate::helper::{self, FetchOptions, Fetched};
use crate::recovery::{LinkRecovery, LinkResult};

const SPIDER_FILE: &str = "__torrents_cache__";
const RSS_FILE: &str = "__rss_cache__";

/// 候选识别服务。
pub trait CandidateRecognizer: Send + Sync {
    /// 解析标题用的识别选项。
    fn parse_options(&self) -> Arc<ParseOptions>;

    /// `MediaChain().recognize_by_meta(meta, media_source=…)`。
    fn recognize_by_meta<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        media_source: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>>;

    /// `MediaChain().recognize_media(meta=…, media_source=…, media_id=…)`。
    fn recognize_media<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        media_source: &'a str,
        media_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>>;
}

/// 缓存与抓取模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheKind {
    /// 站点首页
    Spider,
    /// 站点订阅
    Rss,
}

impl CacheKind {
    /// 当前订阅模式（`SUBSCRIBE_MODE`）对应的缓存；只有 `spider` 使用首页缓存。
    #[must_use]
    pub fn from_mode(mode: &str) -> Self {
        if mode == "spider" {
            Self::Spider
        } else {
            Self::Rss
        }
    }

    const fn file(self) -> &'static str {
        match self {
            Self::Spider => SPIDER_FILE,
            Self::Rss => RSS_FILE,
        }
    }

    const fn source(self) -> &'static str {
        match self {
            Self::Spider => "spider",
            Self::Rss => "rss",
        }
    }
}

/// 种子缓存用到的部署配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheSettings {
    /// `SUBSCRIBE_MODE`
    pub subscribe_mode: String,
    /// `NO_CACHE_SITE_KEY`
    pub no_cache_site_key: String,
    /// 每批处理的资源数
    pub refresh_batch_size: usize,
    /// 每个站点的缓存容量
    pub torrent_cache_size: usize,
}

impl CacheSettings {
    /// 从部署配置读取。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings) -> Self {
        let conf = settings.conf();
        let size = |value: i64| usize::try_from(value).unwrap_or(0);
        Self {
            subscribe_mode: settings.subscribe_mode.clone(),
            no_cache_site_key: settings.no_cache_site_key.clone(),
            refresh_batch_size: size(conf.refresh),
            torrent_cache_size: size(conf.torrents),
        }
    }
}

/// 全进程共用的状态：RSS 地址恢复、缓存写锁与正在刷新的站点。克隆共享。
#[derive(Debug, Clone, Default)]
pub struct RssRuntime {
    /// 站点 RSS 地址的补全与续期
    pub recovery: LinkRecovery,
    mutation: Arc<tokio::sync::Mutex<()>>,
    refreshing: Arc<Mutex<HashSet<i64>>>,
    expired_notifier: ExpiredNotifier,
}

/// RSS 地址续期失败的通知：站点域名与原因。
pub type ExpiredNotice = Arc<dyn Fn(String, String) -> BoxFuture<'static, ()> + Send + Sync>;

#[derive(Clone, Default)]
struct ExpiredNotifier(Arc<OnceLock<ExpiredNotice>>);

impl std::fmt::Debug for ExpiredNotifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ExpiredNotifier")
    }
}

/// 站点刷新许可；离开作用域时释放。
struct Refreshing<'a>(&'a RssRuntime, i64);

impl Drop for Refreshing<'_> {
    fn drop(&mut self) {
        let mut sites = self.0.refreshing.lock();
        sites
            .as_mut()
            .unwrap_or_else(|e: &mut PoisonError<_>| e.get_mut())
            .remove(&self.1);
    }
}

impl RssRuntime {
    /// 注入续期失败的通知（只生效一次）；没有注入时只写日志。
    pub fn set_expired_notice(&self, notice: ExpiredNotice) {
        let _ = self.expired_notifier.0.set(notice);
    }

    fn admit(&self, site_id: i64) -> Option<Refreshing<'_>> {
        self.refreshing
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(site_id)
            // 惰性构造：未获准时不能产生许可，否则其析构会释放别人的占用。
            .then(|| Refreshing(self, site_id))
    }
}

/// 按站点域名分组的缓存，保持写入顺序。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TorrentSnapshot(pub Vec<(String, Vec<DownloadContext>)>);

impl TorrentSnapshot {
    /// 站点的缓存；没有该站点时为 `None`。
    #[must_use]
    pub fn get(&self, domain: &str) -> Option<&Vec<DownloadContext>> {
        self.0.iter().find(|(d, _)| d == domain).map(|(_, c)| c)
    }

    fn get_mut(&mut self, domain: &str) -> Option<&mut Vec<DownloadContext>> {
        self.0.iter_mut().find(|(d, _)| d == domain).map(|(_, c)| c)
    }

    fn insert(&mut self, domain: &str, contexts: Vec<DownloadContext>) {
        match self.get_mut(domain) {
            Some(slot) => *slot = contexts,
            None => self.0.push((domain.to_owned(), contexts)),
        }
    }

    /// 全部站点的条目数。
    #[must_use]
    pub fn count(&self) -> usize {
        self.0.iter().map(|(_, contexts)| contexts.len()).sum()
    }

    /// 逐条写出：整份搭成 JSON 树要占用文件大小十几倍的内存，每次刷新都会来一遍。
    fn encode(&self) -> Result<Vec<u8>, serde_json::Error> {
        let mut out = vec![b'{'];
        for (index, (domain, contexts)) in self.0.iter().enumerate() {
            if index > 0 {
                out.push(b',');
            }
            serde_json::to_writer(&mut out, domain)?;
            out.extend_from_slice(b":[");
            for (index, context) in contexts.iter().enumerate() {
                if index > 0 {
                    out.push(b',');
                }
                serde_json::to_writer(&mut out, &encode(context)?)?;
            }
            out.push(b']');
        }
        out.push(b'}');
        Ok(out)
    }

    fn decode(content: &[u8]) -> Result<Self, String> {
        serde_json::from_slice::<Sites>(content)
            .map(|sites| Self(sites.0))
            .map_err(|e| e.to_string())
    }
}

/// 缓存文件的内容，逐条转换，理由同 [`TorrentSnapshot::encode`]。
struct Sites(Vec<(String, Vec<DownloadContext>)>);

impl<'de> Deserialize<'de> for Sites {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Entries;
        impl<'de> Visitor<'de> for Entries {
            type Value = Sites;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("按站点分组的种子缓存")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Sites, A::Error> {
                let mut out = Vec::new();
                while let Some((domain, entries)) = map.next_entry::<String, Vec<Entry>>()? {
                    out.push((domain, entries.into_iter().map(|entry| entry.0).collect()));
                }
                Ok(Sites(out))
            }
        }
        deserializer.deserialize_map(Entries)
    }
}

struct Entry(DownloadContext);

impl<'de> Deserialize<'de> for Entry {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        decode(&value).map(Self).map_err(D::Error::custom)
    }
}

/// 缓存只含刷新与重新识别会写入的字段；下载选择结果不进缓存。
fn encode(context: &DownloadContext) -> Result<Value, serde_json::Error> {
    Ok(json!({
        "meta_info": serde_json::to_value(&context.meta)?,
        "media_info": context.media.as_ref().map(MediaInfo::fields),
        "torrent_info": context.torrent.as_ref().map(TorrentInfo::fields),
        "media_recognize_fail_count": context.media_recognize_fail_count,
        "resource_source": context.resource_source,
        "match_source": context.match_source,
        "candidate_recognized": context.candidate_recognized,
        "media_info_is_target": context.media_info_is_target,
    }))
}

fn decode(value: &Value) -> Result<DownloadContext, String> {
    let text = |name: &str| value[name].as_str().unwrap_or("unknown").to_owned();
    let flag = |name: &str| value[name].as_bool().unwrap_or(false);
    Ok(DownloadContext {
        meta: serde_json::from_value(value["meta_info"].clone()).map_err(|e| e.to_string())?,
        media: value["media_info"]
            .as_object()
            .map(MediaInfo::from_dict)
            .transpose()
            .map_err(|e| e.to_string())?,
        torrent: value["torrent_info"]
            .as_object()
            .map(TorrentInfo::from_dict),
        media_recognize_fail_count: value["media_recognize_fail_count"].as_i64().unwrap_or(0),
        resource_source: text("resource_source"),
        match_source: text("match_source"),
        candidate_recognized: flag("candidate_recognized"),
        media_info_is_target: flag("media_info_is_target"),
        ..DownloadContext::default()
    })
}

/// 缓存条目的摘要键：标题与描述拼接后的 MD5（缺失写成 `None`）。
#[must_use]
pub fn torrent_hash(torrent: &TorrentInfo) -> String {
    let part = |value: Option<String>| value.unwrap_or_else(|| "None".to_owned());
    let text = part(torrent.title()) + &part(torrent.description());
    hex::encode(Md5::digest(text.as_bytes()))
}

fn has_hash(context: &DownloadContext, hash: &str) -> bool {
    context
        .torrent
        .as_ref()
        .is_some_and(|torrent| torrent_hash(torrent) == hash)
}

/// 资源的去重键：优先站点和种子 ID，缺少稳定身份时用标题与副标题。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CacheKey {
    Resource(String, String),
    Title(Option<i64>, Option<String>, Option<String>),
}

fn cache_key(torrent: &TorrentInfo) -> CacheKey {
    match torrent_resource_identity(&resource_ref(torrent.fields())) {
        Some((site, id)) => CacheKey::Resource(site, id),
        None => CacheKey::Title(torrent.site(), torrent.title(), torrent.description()),
    }
}

/// `_refresh_cached_torrents`：刷新已有资源信息，保留未变标题的识别结果；标题变化时移除旧候选并当作新资源返回。
fn merge_cached(
    torrents: &[TorrentInfo],
    cached: &mut Vec<DownloadContext>,
) -> Vec<(CacheKey, TorrentInfo)> {
    let mut slots: Vec<Option<DownloadContext>> = cached.drain(..).map(Some).collect();
    let mut index: HashMap<CacheKey, usize> = HashMap::new();
    for (at, context) in slots.iter().enumerate() {
        if let Some(torrent) = context.as_ref().and_then(|c| c.torrent.as_ref()) {
            index.insert(cache_key(torrent), at);
        }
    }
    let mut fresh: Vec<(CacheKey, TorrentInfo)> = Vec::new();
    for torrent in torrents {
        if torrent.enclosure().is_none_or(|url| url.is_empty()) {
            continue;
        }
        let key = cache_key(torrent);
        if let Some(at) = index.get(&key).copied() {
            let previous = slots[at].as_mut().and_then(|c| c.torrent.as_mut());
            if let Some(previous) = previous
                && previous.title() == torrent.title()
                && previous.description() == torrent.description()
            {
                *previous = torrent.clone();
                continue;
            }
            slots[at] = None;
            index.remove(&key);
        }
        match fresh.iter_mut().find(|(k, _)| *k == key) {
            Some(slot) => slot.1 = torrent.clone(),
            None => fresh.push((key, torrent.clone())),
        }
    }
    cached.extend(slots.into_iter().flatten());
    fresh
}

/// 单个站点刷新的执行事实，不含凭据。
#[derive(Debug, Clone, PartialEq)]
pub struct SiteFact {
    /// 站点 ID
    pub id: Value,
    /// 站点名称
    pub name: Value,
    /// 结论：站点观察的取值，或 `unknown`
    pub status: &'static str,
    /// 是否实际请求了站点
    pub attempted: bool,
    /// 建议的再次刷新间隔（秒）
    pub retry_after: f64,
    /// 刷新后该站的候选数；没有刷新时为 `None`
    pub candidates: Option<usize>,
    /// 本轮新识别的候选数
    pub new_candidates: Option<usize>,
    /// 耗时（秒）
    pub seconds: Option<f64>,
}

impl SiteFact {
    /// Python 事实字典的 JSON 形式，没有的计数不写出。
    #[must_use]
    pub fn to_value(&self) -> Map<String, Value> {
        let mut fact = Map::new();
        fact.insert("id".into(), self.id.clone());
        fact.insert("name".into(), self.name.clone());
        fact.insert("status".into(), self.status.into());
        fact.insert("attempted".into(), self.attempted.into());
        fact.insert("retry_after".into(), self.retry_after.into());
        for (name, count) in [
            ("candidates", self.candidates),
            ("new_candidates", self.new_candidates),
        ] {
            if let Some(count) = count {
                fact.insert(name.into(), count.into());
            }
        }
        if let Some(seconds) = self.seconds {
            fact.insert("seconds".into(), seconds.into());
        }
        fact
    }
}

/// 单个站点的刷新结果。
#[derive(Debug, Clone, PartialEq)]
pub struct SiteRefresh {
    /// 站点域名
    pub domain: String,
    /// 该站最新的共享候选
    pub contexts: Vec<DownloadContext>,
    /// 执行事实
    pub fact: SiteFact,
}

/// 刷新进度：百分比、说明与数据。
pub type ProgressFn<'a> = &'a (dyn Fn(f64, &str, Map<String, Value>) + Send + Sync);

/// 重新识别的结论：是否成功、用户消息与媒体身份。
pub type Reidentified = (bool, String, Option<Value>);

/// 种子刷新与缓存服务。
#[derive(Clone)]
pub struct TorrentsChain {
    /// 站点访问
    pub access: SiteAccess,
    /// 全进程共用的状态
    pub runtime: RssRuntime,
    /// 缓存文件
    pub cache: TorrentFileCache,
    /// 无效下载地址记忆
    pub invalid: InvalidTorrentCache,
    /// 候选识别
    pub recognizer: Arc<dyn CandidateRecognizer>,
    /// 部署配置
    pub settings: CacheSettings,
}

impl std::fmt::Debug for TorrentsChain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TorrentsChain")
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

fn truthy(value: Option<&Value>) -> bool {
    mp_media::text::truthy(value)
}

/// 媒体身份的来源；没有识别出身份时为 `None`。
fn identity_source(media: &MediaInfo) -> Option<String> {
    media.identity().map(|(source, _)| source)
}

impl TorrentsChain {
    /// 当前订阅模式对应的缓存。
    #[must_use]
    pub fn current_kind(&self) -> CacheKind {
        CacheKind::from_mode(&self.settings.subscribe_mode)
    }

    /// `get_torrents`：读取缓存；读不出来时记日志并当作空缓存。
    ///
    /// # Errors
    ///
    /// 缓存文件无法读取。
    pub async fn torrents(&self, kind: CacheKind) -> Result<TorrentSnapshot, String> {
        let cache = self.cache.clone();
        blocking(move || {
            let content = cache.get(kind.file()).map_err(|e| e.to_string())?;
            let Some(content) = content.filter(|c| !c.is_empty()) else {
                return Ok(TorrentSnapshot::default());
            };
            Ok(TorrentSnapshot::decode(&content).unwrap_or_else(|error| {
                tracing::error!("加载缓存 {} 出错：{error}", kind.file());
                TorrentSnapshot::default()
            }))
        })
        .await
    }

    async fn save(&self, snapshot: TorrentSnapshot, kind: CacheKind) -> Result<(), String> {
        let cache = self.cache.clone();
        blocking(move || {
            let content = snapshot.encode().map_err(|e| e.to_string())?;
            cache.set(kind.file(), &content).map_err(|e| e.to_string())
        })
        .await
        .inspect_err(|error| tracing::error!("保存缓存 {} 出错：{error}", kind.file()))
    }

    /// `clear_torrents`：清理两种缓存。
    ///
    /// # Errors
    ///
    /// 缓存文件无法删除。
    pub async fn clear(&self) -> Result<(), String> {
        tracing::info!("开始清理种子缓存数据 ...");
        let _guard = self.runtime.mutation.lock().await;
        let cache = self.cache.clone();
        blocking(move || {
            for file in [SPIDER_FILE, RSS_FILE] {
                cache.delete(file).map_err(|e| e.to_string())?;
            }
            Ok(())
        })
        .await?;
        tracing::info!("种子缓存数据清理完成");
        Ok(())
    }

    /// 删除指定条目。返回是否成功与用户消息。
    ///
    /// # Errors
    ///
    /// 缓存文件无法读取。
    pub async fn delete(&self, domain: &str, hash: &str) -> Result<(bool, String), String> {
        let kind = self.current_kind();
        let _guard = self.runtime.mutation.lock().await;
        let mut snapshot = self.torrents(kind).await?;
        let Some(contexts) = snapshot.get_mut(domain) else {
            return Ok((false, format!("站点 {domain} 缓存不存在")));
        };
        let before = contexts.len();
        contexts.retain(|context| context.torrent.is_some() && !has_hash(context, hash));
        if contexts.len() == before {
            return Ok((false, "未找到指定的种子".to_owned()));
        }
        // 与 Python 相同：保存失败只记日志。
        let _ = self.save(snapshot, kind).await;
        Ok((true, "种子删除成功".to_owned()))
    }

    /// `browse`：浏览站点首页。返回种子、观察到的结论与是否发出请求。
    async fn browse(&self, domain: &str, page: i64) -> Result<Page, String> {
        tracing::info!("开始获取站点 {domain} 最新种子 ...");
        let site = self.indexer(domain).await?;
        if !truthy(Some(&site)) {
            tracing::error!("站点 {domain} 不存在！");
            return Ok(Page::default());
        }
        let report = self
            .access
            .clone()
            .rejecting_error_status()
            .search_torrents(&site, None, None, None, page)
            .await;
        Ok(Page {
            torrents: report.torrents.iter().map(TorrentInfo::from_dict).collect(),
            observed: (report.outcome != SearchOutcome::Skipped)
                .then_some((report.outcome, report.attempted)),
        })
    }

    async fn indexer(&self, domain: &str) -> Result<Value, String> {
        self.access
            .sites()?
            .indexer(domain)
            .await
            .map_err(|e| e.to_string())
    }

    /// `rss`：获取站点订阅，补全缺失地址，并在明确过期后同轮恢复一次；普通网络故障不触发凭据更新。
    ///
    /// # Errors
    ///
    /// 站点资源服务不可用。
    pub async fn rss(&self, domain: &str) -> Result<Vec<TorrentInfo>, String> {
        tracing::info!("开始获取站点 {domain} RSS ...");
        let site = self.indexer(domain).await?;
        if !truthy(Some(&site)) {
            tracing::error!("站点 {domain} 不存在！");
            return Ok(Vec::new());
        }
        let items = match self.rss_items(domain, &site).await {
            RssOutcome::Skipped => return Ok(Vec::new()),
            RssOutcome::Failed => {
                tracing::error!("站点 {domain} RSS返回格式无效！");
                return Ok(Vec::new());
            }
            RssOutcome::Items(items) if items.is_empty() => {
                tracing::error!("站点 {domain} 未获取到RSS数据！");
                return Ok(Vec::new());
            }
            RssOutcome::Items(items) => items,
        };
        let field = |name: &str| site.get(name).cloned().unwrap_or(Value::Null);
        // RSS 报文不带站点分类，按站点媒体类型补充。
        let category = site
            .get("media_type")
            .and_then(Value::as_str)
            .and_then(
                |kind| match mp_config::py_strip(kind).to_lowercase().as_str() {
                    "movie" => Some(MediaType::Movie),
                    "tv" => Some(MediaType::Tv),
                    _ => None,
                },
            )
            .map(MediaType::as_str);
        let order = site
            .get("pri")
            .and_then(|pri| match pri {
                Value::String(text) => mp_config::py_strip(text).parse().ok(),
                other => other.as_i64(),
            })
            .unwrap_or(0);
        let ua = self
            .access
            .settings()
            .site_ua(site.get("ua").and_then(Value::as_str));
        let mut base = TorrentInfo::new();
        base.set("site", field("id"));
        base.set("site_name", field("name"));
        base.set("site_cookie", field("cookie"));
        base.set("site_ua", json!(ua));
        base.set("site_proxy", json!(truthy(site.get("proxy"))));
        base.set("site_order", json!(order));
        base.set("site_downloader", field("downloader"));
        base.set("category", json!(category));
        Ok(items
            .into_iter()
            .filter(|item| !item.title.is_empty())
            .map(|item| {
                let mut torrent = base.clone();
                let (description, labels) =
                    crate::subtitle::from_description(&item.description, &item.title);
                torrent.set("title", json!(item.title));
                torrent.set("description", json!(description));
                torrent.set("labels", json!(labels));
                torrent.set("enclosure", json!(item.enclosure));
                torrent.set("page_url", json!(item.link));
                torrent.set("size", json!(item.size));
                torrent.set("pubdate", json!(item.pubdate));
                torrent
            })
            .collect())
    }

    /// `_rss_items`：区分空配置、手工无效地址、明确过期和临时故障，每轮只恢复一次。
    async fn rss_items(&self, domain: &str, site: &Value) -> RssOutcome {
        let configured = site.get("rss").and_then(Value::as_str);
        let Some(url) = configured.and_then(normalize_http_url) else {
            let blank = match site.get("rss") {
                Some(Value::String(text)) => mp_config::py_strip(text).is_empty(),
                other => !truthy(other),
            };
            if !blank {
                tracing::warn!("站点 {domain} RSS地址无效，跳过获取");
                return RssOutcome::Skipped;
            }
            let renewed = self.renew(domain, None).await;
            return self.recovered(renewed, site).await;
        };
        match helper::fetch(&self.access, &url, &self.fetch_options(site)).await {
            Fetched::Items(items) => RssOutcome::Items(items),
            Fetched::Failed => RssOutcome::Failed,
            Fetched::Expired => {
                let complete = ["url", "cookie"]
                    .iter()
                    .all(|name| site.get(name).is_some_and(Value::is_string));
                if !complete {
                    return RssOutcome::Failed;
                }
                let renewed = self.renew(domain, Some(&url)).await;
                self.recovered(renewed, site).await
            }
        }
    }

    fn fetch_options(&self, site: &Value) -> FetchOptions {
        FetchOptions {
            rate: Some(rate_config(site)),
            proxy: truthy(site.get("proxy")),
            timeout: site.get("timeout").and_then(|timeout| match timeout {
                Value::String(text) => mp_config::py_strip(text).parse().ok(),
                other => other.as_i64(),
            }),
            ua: self
                .access
                .settings()
                .site_ua(site.get("ua").and_then(Value::as_str)),
        }
    }

    /// 复用续期时的验证结果；并发手工改成新地址时最多补抓一次，不递归续期。
    async fn recovered(&self, result: LinkResult, site: &Value) -> RssOutcome {
        let Some(url) = result.url else {
            return RssOutcome::Failed;
        };
        if let Some(items) = result.items {
            return RssOutcome::Items(items);
        }
        match helper::fetch(&self.access, &url, &self.fetch_options(site)).await {
            Fetched::Items(items) => RssOutcome::Items(items),
            Fetched::Expired | Fetched::Failed => RssOutcome::Failed,
        }
    }

    /// 补全或续期；被退避策略选中的过期失败发送站点通知。
    async fn renew(&self, domain: &str, expired_url: Option<&str>) -> LinkResult {
        let result = self
            .runtime
            .recovery
            .ensure(&self.access, domain, expired_url)
            .await;
        if result.notify {
            tracing::warn!(
                "【站点 {domain} RSS链接已过期，自动更新失败】{}",
                result.message
            );
            if let Some(notice) = self.runtime.expired_notifier.0.get() {
                notice(domain.to_owned(), result.message.clone()).await;
            }
        }
        result
    }

    /// `_fetch_refresh_resources`：在缓存锁外抓取站点页面，区分成功空页、失败和未发请求的限流。
    async fn fetch(
        &self,
        domain: &str,
        indexer: &Value,
        kind: CacheKind,
    ) -> Result<(Vec<TorrentInfo>, SiteFact), String> {
        let mut torrents = Vec::new();
        let mut observed = Vec::new();
        match kind {
            CacheKind::Rss => torrents = self.rss(domain).await?,
            CacheKind::Spider => {
                for page in 0..2 {
                    let page = self.browse(domain, page).await?;
                    observed.extend(page.observed);
                    let empty = page.torrents.is_empty();
                    torrents.extend(page.torrents);
                    if empty {
                        break;
                    }
                }
            }
        }
        // 没有观察事实时保留未知，不把空列表当作成功。
        let status = if observed.is_empty() {
            if torrents.is_empty() {
                "unknown"
            } else {
                "success"
            }
        } else {
            observed
                .iter()
                .find(|(outcome, _)| *outcome != SearchOutcome::Success)
                .map_or("success", |(outcome, _)| outcome.as_str())
        };
        let limiter = self.access.clone().into_deps().limiter;
        let cooldown = mp_site::throttle::site_request_cooldown(&limiter, &rate_config(indexer));
        let fact = SiteFact {
            id: indexer.get("id").cloned().unwrap_or(Value::Null),
            name: indexer.get("name").cloned().unwrap_or(Value::Null),
            status,
            attempted: observed.is_empty() || observed.iter().any(|(_, attempted)| *attempted),
            retry_after: cooldown.max(60.0),
            candidates: None,
            new_candidates: None,
            seconds: None,
        };
        Ok((torrents, fact))
    }

    /// `_refresh_site_cache`：读取最新快照与本站的有效资源；调用方持有缓存锁。
    async fn site_snapshot(
        &self,
        domain: &str,
        kind: CacheKind,
    ) -> Result<(TorrentSnapshot, Vec<DownloadContext>), String> {
        let snapshot = self.torrents(kind).await?;
        let mut contexts = snapshot.get(domain).cloned().unwrap_or_default();
        contexts.retain(|context| {
            context
                .torrent
                .as_ref()
                .is_some_and(|t| !self.invalid.is_invalid(t.enclosure().as_deref()))
        });
        Ok((snapshot, contexts))
    }

    /// 站点是否配置为不缓存资源。
    fn no_cache(&self, domain: &str) -> bool {
        self.settings
            .no_cache_site_key
            .split(',')
            .map(mp_config::py_strip)
            .any(|key| !key.is_empty() && domain.contains(key))
    }

    /// `refresh_site`：独占一个站点直至抓取、识别和缓存合并结束，其他站点可同时处理。
    ///
    /// # Errors
    ///
    /// 站点配置缺少编号、站点资源服务不可用、媒体识别出错或缓存无法保存。
    pub async fn refresh_site(
        &self,
        indexer: &Value,
        kind: CacheKind,
    ) -> Result<SiteRefresh, String> {
        let site_id = indexer
            .get("id")
            .and_then(Value::as_i64)
            .ok_or("站点配置缺少编号")?;
        let domain = mp_site::domain::site_domain(indexer.get("domain").and_then(Value::as_str))
            .map_err(|e| e.to_string())?;
        let Some(_admission) = self.runtime.admit(site_id) else {
            let _guard = self.runtime.mutation.lock().await;
            let (_, contexts) = self.site_snapshot(&domain, kind).await?;
            return Ok(SiteRefresh {
                domain,
                contexts,
                fact: SiteFact {
                    id: json!(site_id),
                    name: indexer.get("name").cloned().unwrap_or(Value::Null),
                    status: "deferred",
                    attempted: false,
                    retry_after: 60.0,
                    candidates: None,
                    new_candidates: None,
                    seconds: None,
                },
            });
        };
        let started = Instant::now();
        let (mut resources, mut fact) = self.fetch(&domain, indexer, kind).await?;
        // 优先处理新发布资源。
        resources
            .sort_by_cached_key(|t| std::cmp::Reverse(t.str_field("pubdate").unwrap_or_default()));
        resources.truncate(self.settings.refresh_batch_size);
        let mut cached = {
            let _guard = self.runtime.mutation.lock().await;
            self.site_snapshot(&domain, kind).await?.1
        };
        if self.no_cache(&domain) {
            cached.clear();
        }
        let mut prepared = HashMap::new();
        for (key, torrent) in merge_cached(&resources, &mut cached) {
            prepared.insert(key, self.identify(torrent, kind).await?);
        }
        let contexts = self.commit(&domain, kind, &resources, &prepared).await?;
        fact.candidates = Some(contexts.len());
        fact.new_candidates = Some(prepared.len());
        fact.seconds = Some(started.elapsed().as_secs_f64());
        Ok(SiteRefresh {
            domain,
            contexts,
            fact,
        })
    }

    /// `_commit_refresh_resources`：重新读取并合并单站快照，保留其他站点的写入及期间人工修正的识别结果。
    async fn commit(
        &self,
        domain: &str,
        kind: CacheKind,
        resources: &[TorrentInfo],
        prepared: &HashMap<CacheKey, DownloadContext>,
    ) -> Result<Vec<DownloadContext>, String> {
        let _guard = self.runtime.mutation.lock().await;
        let (mut snapshot, mut contexts) = self.site_snapshot(domain, kind).await?;
        if self.no_cache(domain) && !resources.is_empty() {
            contexts.clear();
        }
        for (key, _) in merge_cached(resources, &mut contexts) {
            contexts.extend(prepared.get(&key).cloned());
        }
        let extra = contexts
            .len()
            .saturating_sub(self.settings.torrent_cache_size);
        contexts.drain(..extra);
        // 内容没变就不写：文件装着所有站点的资源，每次都要整份重写（官方 561f3c532 同样处理）。
        if snapshot.get(domain) != Some(&contexts) {
            snapshot.insert(domain, contexts.clone());
            self.save(snapshot, kind).await?;
        }
        Ok(contexts)
    }

    /// `_build_refresh_context`：识别单个种子并构造缓存上下文。
    async fn identify(
        &self,
        torrent: TorrentInfo,
        kind: CacheKind,
    ) -> Result<DownloadContext, String> {
        let title = torrent.title().unwrap_or_default();
        tracing::info!("处理资源：{title} ...");
        let mut meta = parse_metainfo(
            &title,
            torrent.description().as_deref(),
            None,
            &self.recognizer.parse_options(),
        );
        let applied = meta.org_string.as_deref().unwrap_or("");
        if title != applied {
            tracing::info!("种子名称应用识别词后发生改变：{title} => {applied}");
        }
        if torrent.category().as_deref() == Some(MediaType::Tv.as_str()) {
            meta.media_type = MediaType::Tv;
        }
        let mut media = self
            .recognizer
            .recognize_by_meta(&mut meta, None)
            .await?
            .unwrap_or_default();
        media.clear();
        let mut context = DownloadContext::new(meta, media, torrent);
        kind.source().clone_into(&mut context.resource_source);
        apply_identity(&mut context);
        Ok(context)
    }

    /// `refresh`：依次刷新所选站点并合并共享候选。
    ///
    /// `sites` 为空时使用系统配置 `RssSites`，仍为空则为全部站点；纯音乐站点不参与。同一域名出现多次时后者覆盖前者。
    ///
    /// # Errors
    ///
    /// 读取系统配置或站点目录失败，或任一站点刷新出错。
    pub async fn refresh(
        &self,
        kind: Option<CacheKind>,
        sites: &[i64],
        progress: Option<ProgressFn<'_>>,
    ) -> Result<Vec<SiteRefresh>, String> {
        let kind = kind.unwrap_or_else(|| self.current_kind());
        let indexers = self.refresh_indexers(sites).await?;
        let total = indexers.len();
        let data = |finished: usize, current: Option<&Value>| {
            let mut data = Map::new();
            data.insert("total".into(), json!(total));
            data.insert("finished".into(), json!(finished));
            if let Some(current) = current {
                data.insert("current".into(), current["id"].clone());
            }
            data
        };
        let mut results: Vec<SiteRefresh> = Vec::new();
        for (index, indexer) in indexers.iter().enumerate() {
            if let Some(progress) = progress {
                let name = indexer
                    .get("name")
                    .map_or_else(|| "None".to_owned(), mp_media::text::py_str);
                #[allow(clippy::cast_precision_loss)]
                let value = index as f64 / total as f64 * 100.0;
                let text = format!("正在刷新站点资源（{}/{total}）{name} ...", index + 1);
                progress(value, &text, data(index, Some(indexer)));
            }
            let result = self.refresh_site(indexer, kind).await?;
            match results.iter_mut().find(|r| r.domain == result.domain) {
                Some(slot) => *slot = result,
                None => results.push(result),
            }
        }
        if let Some(progress) = progress {
            progress(100.0, "站点资源刷新完成", data(results.len(), None));
        }
        Ok(results)
    }

    /// `refresh_indexers`：刷新入口共享的有效站点范围；`sites` 为空时使用系统配置 `RssSites`，仍为空则为全部站点，
    /// 纯音乐站点不参与。
    ///
    /// # Errors
    ///
    /// 系统配置或站点目录无法读取。
    pub async fn refresh_indexers(&self, sites: &[i64]) -> Result<Vec<Value>, String> {
        let selected: Vec<Value> = if sites.is_empty() {
            let text: Option<Option<String>> = sqlx::query_scalar(
                "SELECT value::text FROM systemconfig WHERE key = 'RssSites' ORDER BY id LIMIT 1",
            )
            .fetch_optional(self.access.pool())
            .await
            .map_err(|e| e.to_string())?;
            text.flatten()
                .and_then(|text| serde_json::from_str(&text).ok())
                .unwrap_or_default()
        } else {
            sites.iter().map(|id| json!(id)).collect()
        };
        let mut indexers = self
            .access
            .sites()?
            .indexers()
            .await
            .map_err(|e| e.to_string())?;
        indexers.retain(|indexer| {
            (selected.is_empty() || indexer.get("id").is_some_and(|id| selected.contains(id)))
                && !is_music_only_indexer(indexer)
        });
        Ok(indexers)
    }

    /// 重新识别指定条目并保存；识别成功后清除该资源的下载失败记录与无效地址标记，不提交下载。
    ///
    /// # Errors
    ///
    /// 缓存文件无法读取或媒体识别出错。
    pub async fn reidentify(
        &self,
        domain: &str,
        hash: &str,
        media_source: Option<&str>,
        media_id: Option<&str>,
    ) -> Result<Reidentified, String> {
        let failed = |message: &str| Ok((false, message.to_owned(), None));
        let kind = self.current_kind();
        let snapshot = self.torrents(kind).await?;
        let Some(contexts) = snapshot.get(domain) else {
            return failed(&format!("站点 {domain} 缓存不存在"));
        };
        let target = contexts
            .iter()
            .find(|context| has_hash(context, hash))
            .and_then(|context| context.torrent.as_ref());
        let Some(target) = target else {
            return failed("未找到指定的种子");
        };
        let mut meta = parse_metainfo(
            &target.title().unwrap_or_default(),
            target.description().as_deref(),
            None,
            &self.recognizer.parse_options(),
        );
        let media = match (media_source, media_id) {
            (None, None) => self.recognizer.recognize_by_meta(&mut meta, None).await?,
            (Some(source), Some(id)) if !source.is_empty() && !id.is_empty() => {
                self.recognizer
                    .recognize_media(&mut meta, source, id)
                    .await?
            }
            _ => return failed("媒体来源和媒体 ID 必须同时提供"),
        };
        let mut media = media.unwrap_or_default();
        media.clear();
        let guard = self.runtime.mutation.lock().await;
        // 识别期间不占写锁；提交时重读当前快照，仅修改本次目标。
        let mut latest = self.torrents(kind).await?;
        let current = latest
            .get_mut(domain)
            .and_then(|contexts| contexts.iter_mut().find(|c| has_hash(c, hash)));
        let Some(current) = current else {
            return failed("种子缓存已刷新，目标条目不存在");
        };
        let original = current.clone();
        current.meta = Some(meta);
        current.media = Some(media.clone());
        current.media_info_is_target = false;
        apply_identity(current);
        let changed = [original, current.clone()];
        if self.save(latest, kind).await.is_err() {
            return failed("种子缓存保存失败，请稍后重试");
        }
        drop(guard);
        if changed[1].candidate_recognized
            && let Err(error) = self.reset_failures(&changed).await
        {
            tracing::error!("重新识别后清除资源下载失败记录失败：{error}");
            return failed("重新识别已保存，但清除下载失败记录失败，请重试");
        }
        let field = |name: &str| media.get(name).cloned().unwrap_or(Value::Null);
        let data = json!({
            "media_name": field("title"),
            "media_year": field("year"),
            "media_type": media.media_type().map_or("", MediaType::as_str),
            "media_source": field("media_source"),
            "media_id": field("media_id"),
        });
        Ok((true, "重新识别完成".to_owned(), Some(data)))
    }

    /// `async_clear_download_failure`：失败台账删除成功后才清除地址标记。
    async fn reset_failures(&self, contexts: &[DownloadContext]) -> Result<(), String> {
        let fingerprints: Vec<String> = contexts
            .iter()
            .filter_map(|context| {
                let media = context.media.as_ref().map(record_media);
                let meta = context.meta.as_ref().map(record_meta);
                let torrent = context.torrent.as_ref().map(TorrentInfo::record);
                let failure = FailureContext {
                    media: media.as_ref(),
                    meta: meta.as_ref(),
                    torrent: torrent.as_ref(),
                };
                build_download_failure_fingerprint(failure, false, None, "")
            })
            .collect();
        let mut conn = self
            .access
            .pool()
            .acquire()
            .await
            .map_err(|e| e.to_string())?;
        mp_history::download_failure::delete_by_fingerprints(&mut conn, &fingerprints)
            .await
            .map_err(|e| e.to_string())?;
        for torrent in contexts.iter().filter_map(|c| c.torrent.as_ref()) {
            self.invalid.remove_invalid(torrent.enclosure().as_deref());
        }
        Ok(())
    }
}

/// 按媒体身份写入候选的识别结论。
fn apply_identity(context: &mut DownloadContext) {
    let source = context.media.as_ref().and_then(identity_source);
    context.candidate_recognized = source.is_some();
    context.media_recognize_fail_count = i64::from(source.is_none());
    context.match_source = source.unwrap_or_else(|| "unknown".to_owned());
}

/// 一页首页资源与站点观察。
#[derive(Default)]
struct Page {
    torrents: Vec<TorrentInfo>,
    observed: Option<(SearchOutcome, bool)>,
}

/// 一轮订阅抓取的结论。
enum RssOutcome {
    /// 手工填写的地址无效，没有抓取
    Skipped,
    Failed,
    Items(Vec<RssItem>),
}

/// 在阻塞线程上读写缓存文件。
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(title: &str) -> DownloadContext {
        DownloadContext {
            meta: Some(parse_metainfo(title, None, None, &ParseOptions::default())),
            torrent: Some(TorrentInfo::from_dict(
                json!({"title": title, "description": "说明 \"引号\"", "seeders": 3})
                    .as_object()
                    .unwrap(),
            )),
            resource_source: "spider".to_owned(),
            ..DownloadContext::default()
        }
    }

    /// 文件内容要与整份转换时一样，升级前后的缓存可以互相读。
    #[test]
    fn cache_content_is_the_plain_json_of_all_sites() {
        let snapshot = TorrentSnapshot(vec![
            (
                "甲.example".to_owned(),
                vec![context("Alpha.S01E01.1080p"), context("Beta.2024.2160p")],
            ),
            ("empty.example".to_owned(), Vec::new()),
            ("b.example".to_owned(), vec![context("Gamma.S02E03.720p")]),
        ]);
        let whole: Map<String, Value> = snapshot
            .0
            .iter()
            .map(|(domain, contexts)| {
                let items = contexts.iter().map(|c| encode(c).unwrap()).collect();
                (domain.clone(), Value::Array(items))
            })
            .collect();
        let content = snapshot.encode().unwrap();
        assert_eq!(content, serde_json::to_vec(&whole).unwrap());
        let read = TorrentSnapshot::decode(&content).unwrap();
        assert_eq!(read.encode().unwrap(), content);
        assert_eq!(
            read.0
                .iter()
                .map(|(d, c)| (d.as_str(), c.len()))
                .collect::<Vec<_>>(),
            [("甲.example", 2), ("empty.example", 0), ("b.example", 1)]
        );
        assert_eq!(TorrentSnapshot::default().encode().unwrap(), b"{}");
        for broken in [
            "[]",
            "{\"a\": 1}",
            "{\"a\": [",
            "{\"a\": [{\"meta_info\": 5}]}",
        ] {
            assert!(
                TorrentSnapshot::decode(broken.as_bytes()).is_err(),
                "{broken}"
            );
        }
    }
}
