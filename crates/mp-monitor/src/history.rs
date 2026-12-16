//! 基于整理历史库的查重闸（Python `TransferDispatcher._should_skip_by_history`，判定策略来自
//! `mp-history` 的 `resolve_history`/`evaluate_history_gate`，与整理链的计划整理段同一套规则）。

use std::sync::Arc;

use mp_history::retry::{FileFingerprint, HistoryGateAction};
use mp_history::{FailedRetryCache, RetryPolicy, TransferHistorySnapshot};
use serde_json::Value;
use sqlx::PgPool;
use tracing::{debug, error, info, warn};

use crate::config::{self, MonitorConfigSource};
use crate::dispatcher::{BoxFuture, FileVersion, HistoryGate};

/// 读取 `TRANSFER_MAX_FAILED_RETRIES` 原始配置值。
pub type MaxFailedRetries = Arc<dyn Fn() -> i64 + Send + Sync>;

/// 整理历史库查重闸。
pub struct DbHistoryGate {
    pool: PgPool,
    cache: &'static FailedRetryCache,
    max_failed_retries: MaxFailedRetries,
    config: Arc<dyn MonitorConfigSource>,
}

impl std::fmt::Debug for DbHistoryGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DbHistoryGate").finish_non_exhaustive()
    }
}

impl DbHistoryGate {
    /// 使用进程共享的失败计数缓存。
    #[must_use]
    pub fn new(
        pool: PgPool,
        max_failed_retries: MaxFailedRetries,
        config: Arc<dyn MonitorConfigSource>,
    ) -> Self {
        Self::with_cache(pool, FailedRetryCache::global(), max_failed_retries, config)
    }

    /// 指定失败计数缓存。
    #[must_use]
    pub fn with_cache(
        pool: PgPool,
        cache: &'static FailedRetryCache,
        max_failed_retries: MaxFailedRetries,
        config: Arc<dyn MonitorConfigSource>,
    ) -> Self {
        Self {
            pool,
            cache,
            max_failed_retries,
            config,
        }
    }

    async fn resolve(
        &self,
        policy: &RetryPolicy<'_>,
        storage: &str,
        src_path: &str,
    ) -> Result<Option<TransferHistorySnapshot>, String> {
        let aliases = storage_aliases(&self.config.storages(), storage);
        let mut conn = self.pool.acquire().await.map_err(|e| e.to_string())?;
        policy
            .resolve_history(&mut conn, src_path, Some(storage), &aliases)
            .await
            .map_err(|e| e.to_string())
    }
}

/// 指向同一存储实例的其他引用（Python `StorageHelper.get_storage_references()` 中值为该存储的其他键）。
#[must_use]
pub fn storage_aliases(storages_value: &Value, storage: &str) -> Vec<String> {
    config::storage_snapshot(storages_value)
        .references()
        .into_iter()
        .filter(|(key, value)| value == storage && key != storage)
        .map(|(key, _)| key)
        .collect()
}

/// 当前文件版本的指纹（与 Python `file_fingerprint` 的取值规则一致）。
#[must_use]
pub fn fingerprint(version: &FileVersion) -> FileFingerprint {
    let size = version.size.map(Value::from);
    let modify_time = version
        .modify_time
        .and_then(serde_json::Number::from_f64)
        .map(Value::Number);
    let fileid = version.fileid.clone().map(Value::String);
    FileFingerprint::from_values(size.as_ref(), modify_time.as_ref(), fileid.as_ref())
}

impl HistoryGate for DbHistoryGate {
    fn should_skip<'a>(
        &'a self,
        storage: &'a str,
        src_path: &'a str,
        version: &'a FileVersion,
    ) -> BoxFuture<'a, Option<bool>> {
        Box::pin(async move {
            let policy = RetryPolicy::new(self.cache, (self.max_failed_retries)());
            let history = match self.resolve(&policy, storage, src_path).await {
                Ok(history) => history,
                Err(err) => {
                    error!("查询整理历史失败: {src_path} - {err}");
                    return None;
                }
            };
            let current = fingerprint(version);
            let action = policy.evaluate_history_gate(
                history.as_ref(),
                &current,
                history.as_ref().map(|h| h.retry_count),
            );
            let description = policy.describe_history_gate(history.as_ref(), &current);
            match action {
                HistoryGateAction::PassFailed => {
                    debug!("上次整理失败（{description}），本次重新送入整理链: {src_path}");
                }
                HistoryGateAction::PassFailedVersionChanged => {
                    info!(
                        "上次整理失败但文件版本已变化（{description}），本次重新送入整理链: {src_path}"
                    );
                }
                HistoryGateAction::PassSizeChanged => {
                    info!("已整理过但文件版本已变化（{description}），重新送入整理链: {src_path}");
                }
                HistoryGateAction::SkipRetryExhausted => {
                    warn!(
                        "整理连续失败 {} 次已达上限，不再自动重试，请手动整理或删除整理记录: {src_path}",
                        policy.max_failed_retries
                    );
                }
                HistoryGateAction::Skip => {
                    debug!("已整理过且文件未变化，跳过: {src_path}");
                }
                HistoryGateAction::PassNoRecord => {}
            }
            Some(action.is_skip())
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn aliases_are_references_to_the_instance() {
        let storages = json!([
            {"type": "u115", "name": "115 网盘", "config": {}},
            {"type": "u115", "name": "115 备用", "id": "u115-2", "config": {}},
            {"type": "alist", "name": "OpenList", "id": "alist-main", "config": {}},
        ]);
        let first = config::storage_snapshot(&storages)
            .references()
            .get("u115")
            .cloned()
            .unwrap();
        assert_eq!(storage_aliases(&storages, &first), vec!["u115".to_owned()]);
        assert_eq!(
            storage_aliases(&storages, "alist-main"),
            vec!["alist".to_owned()]
        );
        assert!(storage_aliases(&storages, "u115-2").is_empty());
        assert!(storage_aliases(&Value::Null, "local").is_empty());
    }

    #[test]
    fn fingerprint_keeps_missing_fields() {
        let full = fingerprint(&FileVersion {
            size: Some(10),
            modify_time: Some(1.5),
            fileid: Some("id".to_owned()),
        });
        assert_eq!(
            full,
            FileFingerprint::from_values(Some(&json!(10)), Some(&json!(1.5)), Some(&json!("id")))
        );
        let empty = fingerprint(&FileVersion::default());
        assert_eq!(empty, FileFingerprint::from_values(None, None, None));
    }
}
