//! 下载历史读取端口（`download_history_repository` 的 `get_by_hash`、`get_by_hashes`）。

use std::future::Future;
use std::pin::Pin;

use mp_history::download_history;
use mp_history::projection::DownloadHistorySnapshot;
use sqlx::PgPool;

/// 装箱的 `Send` 异步结果。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 下载历史读取；错误为可直接写日志的文本（接口按 500 处理）。
pub trait DownloadHistoryLookup: Send + Sync {
    /// 每个哈希的最新历史（去重、忽略空值）。
    fn get_by_hashes<'a>(
        &'a self,
        hashes: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<DownloadHistorySnapshot>, String>>;

    /// 哈希对应的最新历史。
    fn get_by_hash<'a>(
        &'a self,
        hash: &'a str,
    ) -> BoxFuture<'a, Result<Option<DownloadHistorySnapshot>, String>>;
}

impl DownloadHistoryLookup for PgPool {
    fn get_by_hashes<'a>(
        &'a self,
        hashes: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<DownloadHistorySnapshot>, String>> {
        Box::pin(async move {
            let mut conn = self.acquire().await.map_err(|e| e.to_string())?;
            let rows = download_history::get_by_hashes(&mut conn, hashes, None)
                .await
                .map_err(|e| e.to_string())?;
            Ok(rows
                .into_iter()
                .map(DownloadHistorySnapshot::project)
                .collect())
        })
    }

    fn get_by_hash<'a>(
        &'a self,
        hash: &'a str,
    ) -> BoxFuture<'a, Result<Option<DownloadHistorySnapshot>, String>> {
        Box::pin(async move {
            let mut conn = self.acquire().await.map_err(|e| e.to_string())?;
            let row = download_history::get_by_hash(&mut conn, hash)
                .await
                .map_err(|e| e.to_string())?;
            Ok(row.map(DownloadHistorySnapshot::project))
        })
    }
}
