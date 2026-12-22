//! 站点抓取与排程快照的端口，以及日志用的错误脱敏。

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

/// 日志用的错误文本：地址整体隐去，其中可能带有 passkey、RSS 密钥或下载链接。
#[must_use]
pub fn redact(error: &str) -> String {
    let secret = |text: &str| text.contains("://") || text.contains("magnet:");
    let boundary = |c: char| c.is_whitespace() || "\"'<>（）()，。；".contains(c);
    let mut out = String::with_capacity(error.len());
    let mut rest = error;
    while !rest.is_empty() {
        let end = rest.find(boundary).unwrap_or(rest.len());
        let (word, tail) = rest.split_at(end);
        out.push_str(if secret(word) { "<地址>" } else { word });
        let step = tail.chars().next().map_or(0, char::len_utf8);
        out.push_str(&tail[..step]);
        rest = &tail[step..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::redact;

    #[test]
    fn addresses_never_reach_the_log() {
        let error = "error sending request for url (https://pt.example/rss?passkey=k&uid=1)：超时";
        assert_eq!(
            redact(error),
            "error sending request for url (<地址>)：超时"
        );
        assert_eq!(redact("magnet:?xt=urn:btih:abc 无效"), "<地址> 无效");
        assert_eq!(
            redact("数据库错误：pool timed out"),
            "数据库错误：pool timed out"
        );
        assert_eq!(redact("失败：https://a/b?k=1"), "<地址>");
    }
}
