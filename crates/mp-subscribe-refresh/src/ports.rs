//! 站点抓取与排程快照的端口。

use mp_download::submission::DownloadContext;
use mp_rss::torrents::{CacheKind, SiteRefresh, TorrentsChain};
use mp_subscribe::candidates::CandidateGroups;
use mp_subscribe::lookup::BoxFuture;
use mp_torrent::cache::TorrentFileCache;
use serde_json::Value;

/// 排程快照的缓存键。
const SCHEDULE_KEY: &str = "__subscribe_refresh_schedule__";

/// 站点刷新与共享候选。
pub trait RefreshSites: Send + Sync {
    /// 参与刷新的站点；`sites` 为空时沿用默认或全部站点。
    ///
    /// # Errors
    ///
    /// 系统配置或站点目录无法读取。
    fn indexers<'a>(&'a self, sites: &'a [i64]) -> BoxFuture<'a, Result<Vec<Value>, String>>;

    /// 刷新一个站点并合并它的缓存；同一站点正在刷新时不重复访问，返回 `deferred`。
    ///
    /// # Errors
    ///
    /// 抓取、识别或缓存失败。
    fn refresh<'a>(
        &'a self,
        indexer: &'a Value,
        kind: CacheKind,
    ) -> BoxFuture<'a, Result<SiteRefresh, String>>;

    /// 当前共享候选。
    ///
    /// # Errors
    ///
    /// 缓存无法读取。
    fn candidates(&self, kind: CacheKind) -> BoxFuture<'_, Result<CandidateGroups, String>>;

    /// 把匹配前重新识别的结论写回共享候选，返回写回的条数。
    ///
    /// # Errors
    ///
    /// 缓存无法读取或保存。
    fn remember<'a>(
        &'a self,
        contexts: &'a [DownloadContext],
        kind: CacheKind,
    ) -> BoxFuture<'a, Result<usize, String>>;
}

impl RefreshSites for TorrentsChain {
    fn indexers<'a>(&'a self, sites: &'a [i64]) -> BoxFuture<'a, Result<Vec<Value>, String>> {
        Box::pin(self.refresh_indexers(sites))
    }

    fn refresh<'a>(
        &'a self,
        indexer: &'a Value,
        kind: CacheKind,
    ) -> BoxFuture<'a, Result<SiteRefresh, String>> {
        Box::pin(self.refresh_site(indexer, kind))
    }

    fn candidates(&self, kind: CacheKind) -> BoxFuture<'_, Result<CandidateGroups, String>> {
        Box::pin(async move { Ok(self.torrents(kind).await?.0) })
    }

    fn remember<'a>(
        &'a self,
        contexts: &'a [DownloadContext],
        kind: CacheKind,
    ) -> BoxFuture<'a, Result<usize, String>> {
        Box::pin(self.remember_recognition(contexts, kind))
    }
}

/// 排程快照的存取。
pub trait ScheduleStore: Send + Sync {
    /// 上次保存的快照；没有或无法解析时为 `None`。
    ///
    /// # Errors
    ///
    /// 读取失败；调用方不能当作没有快照，否则会丢失冷却状态。
    fn load(&self) -> Result<Option<Value>, String>;

    /// 保存快照。
    ///
    /// # Errors
    ///
    /// 写入失败。
    fn save(&self, snapshot: &Value) -> Result<(), String>;
}

impl ScheduleStore for TorrentFileCache {
    fn load(&self) -> Result<Option<Value>, String> {
        let content = self
            .get(SCHEDULE_KEY)
            .map_err(|error| format!("订阅刷新排程读取失败：{error}"))?;
        let Some(content) = content else {
            return Ok(None);
        };
        let snapshot = serde_json::from_slice(&content);
        Ok(snapshot
            .inspect_err(|error| tracing::warn!("订阅刷新排程已损坏，重新安排：{error}"))
            .ok())
    }

    fn save(&self, snapshot: &Value) -> Result<(), String> {
        self.set(SCHEDULE_KEY, snapshot.to_string().as_bytes())
            .map_err(|error| format!("订阅刷新排程保存失败：{error}"))
    }
}
