//! 整理历史查重闸与失败重试预算（Python `app/application/history/retry.py`）。
//!
//! 失败次数缓存在进程内（与 Python `TTLCache(region="transfer_failed_retry", maxsize=5000,
//! ttl=24h)` 相同的容量与期限），键为 `存储:源路径`，值同时保存文件指纹，使同一路径的新版本
//! 获得独立的重试预算。

use std::collections::{HashMap, VecDeque};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::Value;
use sqlx::PgConnection;

use crate::error::HistoryResult;
use crate::projection::TransferHistorySnapshot;
use crate::py::{py_float, py_int, py_text, strip};

/// 失败重试上限的下限。
pub const MIN_FAILED_RETRIES: i64 = 1;
/// 失败重试上限的上限。
pub const MAX_FAILED_RETRIES: i64 = 10;
/// 失败计数的保存期限（秒）。
pub const FAILED_RETRY_TTL: u64 = 24 * 3600;
/// 失败计数缓存的容量。
pub const FAILED_RETRY_MAXSIZE: usize = 5000;
/// 修改时间超过该秒数才视为新版本。
pub const MODIFY_TIME_TOLERANCE: f64 = 1.0;

/// `max_failed_retries`：把配置值钳制到 `[1, 10]`。
#[must_use]
pub fn clamp_max_failed_retries(raw: i64) -> i64 {
    if raw < MIN_FAILED_RETRIES {
        tracing::warn!(
            "TRANSFER_MAX_FAILED_RETRIES 不能小于 {MIN_FAILED_RETRIES}（当前 {raw}），已按 {MIN_FAILED_RETRIES} 处理"
        );
        return MIN_FAILED_RETRIES;
    }
    if raw > MAX_FAILED_RETRIES {
        tracing::warn!(
            "TRANSFER_MAX_FAILED_RETRIES 不能大于 {MAX_FAILED_RETRIES}（当前 {raw}），已按 {MAX_FAILED_RETRIES} 处理"
        );
        return MAX_FAILED_RETRIES;
    }
    raw
}

/// 区分同一路径文件版本的指纹（`file_fingerprint`），三个字段都可缺失。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FileFingerprint {
    /// 文件大小。
    pub size: Option<i64>,
    /// 修改时间（秒）。
    pub modify_time: Option<f64>,
    /// 存储文件标识。
    pub fileid: Option<String>,
}

impl FileFingerprint {
    /// 由任意 JSON 值构造（`coerce_size`、`coerce_modify_time`、`coerce_fileid`）。
    #[must_use]
    pub fn from_values(
        size: Option<&Value>,
        modify_time: Option<&Value>,
        fileid: Option<&Value>,
    ) -> Self {
        fn present(value: Option<&Value>) -> Option<&Value> {
            value.filter(|v| !v.is_null())
        }
        Self {
            size: present(size).and_then(py_int),
            modify_time: present(modify_time).and_then(py_float),
            fileid: present(fileid)
                .map(|value| strip(&py_text(value)).to_owned())
                .filter(|text| !text.is_empty()),
        }
    }

    /// 由文件项 JSON 的 `size`、`modify_time`、`fileid` 构造；不是对象时为空指纹。
    #[must_use]
    pub fn from_fileitem(fileitem: Option<&Value>) -> Self {
        match fileitem {
            Some(Value::Object(map)) => {
                Self::from_values(map.get("size"), map.get("modify_time"), map.get("fileid"))
            }
            _ => Self::default(),
        }
    }

    /// 是否没有任何可比字段（Python 空字典为假）。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.size.is_none() && self.modify_time.is_none() && self.fileid.is_none()
    }

    /// `_is_file_version_changed`：任一双方都有的字段不同（修改时间允许 1 秒误差）。
    #[must_use]
    pub fn version_changed(&self, current: &Self) -> bool {
        if let (Some(a), Some(b)) = (&self.fileid, &current.fileid)
            && a != b
        {
            return true;
        }
        if let (Some(a), Some(b)) = (self.modify_time, current.modify_time)
            && (a - b).abs() > MODIFY_TIME_TOLERANCE
        {
            return true;
        }
        matches!((self.size, current.size), (Some(a), Some(b)) if a != b)
    }
}

#[derive(Debug, Clone)]
struct RetryEntry {
    count: i64,
    fingerprint: FileFingerprint,
    expires: Instant,
}

/// 失败次数缓存（进程内，超过容量时淘汰最早写入的键）。
#[derive(Debug)]
pub struct FailedRetryCache {
    entries: Mutex<(HashMap<String, RetryEntry>, VecDeque<String>)>,
    ttl: Duration,
    maxsize: usize,
}

static GLOBAL: LazyLock<FailedRetryCache> = LazyLock::new(FailedRetryCache::new);

impl Default for FailedRetryCache {
    fn default() -> Self {
        Self::new()
    }
}

impl FailedRetryCache {
    /// 新建（24 小时期限、5000 条容量）。
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: Mutex::new((HashMap::new(), VecDeque::new())),
            ttl: Duration::from_secs(FAILED_RETRY_TTL),
            maxsize: FAILED_RETRY_MAXSIZE,
        }
    }

    /// 进程共享的缓存（Python 模块级 `_failed_retry_counts`）。
    #[must_use]
    pub fn global() -> &'static Self {
        &GLOBAL
    }

    fn read(&self, key: &str) -> Option<(i64, FileFingerprint)> {
        let mut guard = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let (map, order) = &mut *guard;
        match map.get(key) {
            Some(entry) if entry.expires > Instant::now() => {
                Some((entry.count, entry.fingerprint.clone()))
            }
            Some(_) => {
                map.remove(key);
                order.retain(|k| k != key);
                None
            }
            None => None,
        }
    }

    fn write(&self, key: String, count: i64, fingerprint: FileFingerprint) {
        let mut guard = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let (map, order) = &mut *guard;
        if map.contains_key(&key) {
            order.retain(|k| k != &key);
        }
        order.push_back(key.clone());
        map.insert(
            key,
            RetryEntry {
                count,
                fingerprint,
                expires: Instant::now() + self.ttl,
            },
        );
        while map.len() > self.maxsize {
            match order.pop_front() {
                Some(oldest) => {
                    map.remove(&oldest);
                }
                None => break,
            }
        }
    }

    fn remove(&self, key: &str) {
        let mut guard = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let (map, order) = &mut *guard;
        map.remove(key);
        order.retain(|k| k != key);
    }

    /// 清空（测试用）。
    pub fn clear(&self) {
        let mut guard = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        guard.0.clear();
        guard.1.clear();
    }
}

/// `failed_retry_key`：`{storage or 'local'}:{src}`；源路径为空时为 `None`。
#[must_use]
pub fn failed_retry_key(src: Option<&str>, storage: Option<&str>) -> Option<String> {
    let src = src.filter(|s| !s.is_empty())?;
    let storage = storage.filter(|s| !s.is_empty()).unwrap_or("local");
    Some(format!("{storage}:{src}"))
}

/// 查重闸判定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryGateAction {
    /// 没有历史记录。
    PassNoRecord,
    /// 失败记录且仍在重试预算内。
    PassFailed,
    /// 失败记录但文件版本已变化。
    PassFailedVersionChanged,
    /// 成功记录但文件版本已变化。
    PassSizeChanged,
    /// 失败记录的重试预算已耗尽。
    SkipRetryExhausted,
    /// 已成功整理。
    Skip,
}

impl HistoryGateAction {
    /// 稳定编码。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PassNoRecord => "pass_no_record",
            Self::PassFailed => "pass_failed",
            Self::PassFailedVersionChanged => "pass_failed_version_changed",
            Self::PassSizeChanged => "pass_size_changed",
            Self::SkipRetryExhausted => "skip_retry_exhausted",
            Self::Skip => "skip",
        }
    }

    /// `is_skip_action`。
    #[must_use]
    pub fn is_skip(self) -> bool {
        matches!(self, Self::Skip | Self::SkipRetryExhausted)
    }
}

/// 重试预算：失败次数缓存与已钳制的上限。
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy<'a> {
    /// 失败次数缓存。
    pub cache: &'a FailedRetryCache,
    /// 已钳制到 `[1, 10]` 的上限。
    pub max_failed_retries: i64,
}

impl<'a> RetryPolicy<'a> {
    /// 由缓存与原始配置值构造。
    #[must_use]
    pub fn new(cache: &'a FailedRetryCache, raw_max_failed_retries: i64) -> Self {
        Self {
            cache,
            max_failed_retries: clamp_max_failed_retries(raw_max_failed_retries),
        }
    }

    /// `failed_retry_count`：当前文件版本已累计的连续失败次数（版本变化时为 0）。
    #[must_use]
    pub fn failed_retry_count(
        &self,
        src: Option<&str>,
        storage: Option<&str>,
        current: &FileFingerprint,
    ) -> i64 {
        let Some(key) = failed_retry_key(src, storage) else {
            return 0;
        };
        let (count, recorded) = self.cache.read(&key).unwrap_or_default();
        if !recorded.is_empty() && !current.is_empty() && recorded.version_changed(current) {
            return 0;
        }
        count.max(0)
    }

    /// `record_transfer_failure`：累计一次失败并返回当前版本的连续失败次数。
    #[must_use]
    pub fn record_transfer_failure(
        &self,
        src: Option<&str>,
        storage: Option<&str>,
        current: &FileFingerprint,
    ) -> i64 {
        let Some(key) = failed_retry_key(src, storage) else {
            return 0;
        };
        let (mut count, recorded) = self.cache.read(&key).unwrap_or_default();
        count = count.max(0);
        if !current.is_empty() && (recorded.is_empty() || recorded.version_changed(current)) {
            count = 0;
        }
        count += 1;
        let fingerprint = if current.is_empty() {
            recorded
        } else {
            current.clone()
        };
        self.cache.write(key, count, fingerprint);
        count
    }

    /// `clear_transfer_failures`。
    pub fn clear_transfer_failures(&self, src: Option<&str>, storage: Option<&str>) {
        if let Some(key) = failed_retry_key(src, storage) {
            self.cache.remove(&key);
        }
    }

    /// `evaluate_history_gate`。`retry_count` 为 `None` 时读取缓存。
    #[must_use]
    pub fn evaluate_history_gate(
        &self,
        history: Option<&TransferHistorySnapshot>,
        current: &FileFingerprint,
        retry_count: Option<i64>,
    ) -> HistoryGateAction {
        let Some(history) = history else {
            return HistoryGateAction::PassNoRecord;
        };
        let recorded = FileFingerprint::from_fileitem(history.row.src_fileitem.as_ref());
        if !history.status {
            if recorded.version_changed(current) {
                return HistoryGateAction::PassFailedVersionChanged;
            }
            let retry_count = retry_count.unwrap_or_else(|| {
                self.failed_retry_count(
                    history.row.src.as_deref(),
                    Some(history.row.src_storage.as_str()),
                    current,
                )
            });
            if retry_count >= self.max_failed_retries {
                return HistoryGateAction::SkipRetryExhausted;
            }
            return HistoryGateAction::PassFailed;
        }
        if recorded.version_changed(current) {
            return HistoryGateAction::PassSizeChanged;
        }
        HistoryGateAction::Skip
    }

    /// `describe_history_gate`：查重闸判定的可读说明。
    #[must_use]
    pub fn describe_history_gate(
        &self,
        history: Option<&TransferHistorySnapshot>,
        current: &FileFingerprint,
    ) -> String {
        let Some(history) = history else {
            return "无整理记录".to_owned();
        };
        let recorded = FileFingerprint::from_fileitem(history.row.src_fileitem.as_ref());
        if !history.status {
            let count = history.retry_count;
            if recorded.version_changed(current) {
                return format!(
                    "失败记录 #{}，文件版本已变化，重试预算将重置",
                    history.row.id
                );
            }
            return format!(
                "失败记录 #{}，已重试 {count}/{} 次",
                history.row.id, self.max_failed_retries
            );
        }
        if recorded.size.is_none() && current.size.is_none() {
            return format!("成功记录 #{}，大小不可比对", history.row.id);
        }
        let show = |size: Option<i64>| size.map_or_else(|| "None".to_owned(), |s| s.to_string());
        format!(
            "成功记录 #{}，大小 {} -> {}",
            history.row.id,
            show(recorded.size),
            show(current.size)
        )
    }

    /// `next_failed_retry_count`：合并缓存与历史记录，计算下一次失败要持久化的连续次数。
    #[must_use]
    pub fn next_failed_retry_count(
        &self,
        history: Option<&TransferHistorySnapshot>,
        src: Option<&str>,
        storage: Option<&str>,
        current: &FileFingerprint,
    ) -> i64 {
        let cached = self.failed_retry_count(src, storage, current);
        let mut persisted = 0;
        if let Some(history) = history.filter(|h| !h.status) {
            let history_retry = history.retry_count;
            let action = self.evaluate_history_gate(Some(history), current, Some(history_retry));
            if action != HistoryGateAction::PassFailedVersionChanged {
                persisted = history_retry.max(0);
            }
        }
        cached.max(persisted) + 1
    }

    /// `resolve_history`：按存储身份顺序查历史，优先返回成功记录，否则返回最先命中的失败记录。
    pub async fn resolve_history(
        &self,
        conn: &mut PgConnection,
        src: &str,
        storage: Option<&str>,
        aliases: &[String],
    ) -> HistoryResult<Option<TransferHistorySnapshot>> {
        let mut references: Vec<Option<&str>> = vec![storage];
        for alias in aliases {
            if !references.contains(&Some(alias.as_str())) {
                references.push(Some(alias.as_str()));
            }
        }
        let mut first = None;
        for reference in references {
            let mut matched = crate::transfer_history::get_by_src(&mut *conn, src, reference)
                .await?
                .map(|row| TransferHistorySnapshot::project(row, self));
            if matched.as_ref().is_some_and(|m| !m.status)
                && let Some(success) =
                    crate::transfer_history::get_success_by_src(&mut *conn, src, reference).await?
            {
                matched = Some(TransferHistorySnapshot::project(success, self));
            }
            if matched.as_ref().is_some_and(|m| m.status) {
                return Ok(matched);
            }
            if first.is_none() {
                first = matched;
            }
        }
        Ok(first)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn records_and_resets_by_version() {
        let cache = FailedRetryCache::new();
        let policy = RetryPolicy::new(&cache, 3);
        let v1 = FileFingerprint::from_values(Some(&json!(10)), Some(&json!(100.0)), None);
        assert_eq!(policy.record_transfer_failure(Some("/a"), None, &v1), 1);
        assert_eq!(
            policy.record_transfer_failure(Some("/a"), Some("local"), &v1),
            2
        );
        assert_eq!(policy.failed_retry_count(Some("/a"), None, &v1), 2);
        let v1_jitter = FileFingerprint::from_values(Some(&json!(10)), Some(&json!(100.9)), None);
        assert_eq!(policy.failed_retry_count(Some("/a"), None, &v1_jitter), 2);
        let v2 = FileFingerprint::from_values(Some(&json!(11)), None, None);
        assert_eq!(policy.failed_retry_count(Some("/a"), None, &v2), 0);
        assert_eq!(policy.record_transfer_failure(Some("/a"), None, &v2), 1);
        policy.clear_transfer_failures(Some("/a"), None);
        assert_eq!(policy.failed_retry_count(Some("/a"), None, &v2), 0);
        assert_eq!(policy.record_transfer_failure(None, None, &v2), 0);
    }

    #[test]
    fn clamps_configuration() {
        assert_eq!(clamp_max_failed_retries(0), 1);
        assert_eq!(clamp_max_failed_retries(99), 10);
        assert_eq!(clamp_max_failed_retries(4), 4);
    }
}
