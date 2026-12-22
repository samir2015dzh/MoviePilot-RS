//! 下载失败冷却记录 `downloadfailure` 的仓储（工单 #54；对应 Python `app/db/models/downloadfailure.py`、
//! `app/db/oper/downloadfailure.py` 与 `app/db/adapters/download.py` 的 `TransactionalDownloadFailureRepository`）。
//!
//! 台账既承载真实失败，也承载“重复提交但无新增交付”的退避；指纹与冷却规则在 `mp-download`。
//! 每个函数接收调用方的连接，事务边界由调用方决定。时间都是宿主本地 `%Y-%m-%d %H:%M:%S` 文本，
//! 冷却判断与 Python 相同按字符串比较。

use std::collections::HashMap;

use sqlx::PgConnection;

use crate::download_pending::dedupe_nonempty;
use crate::error::HistoryResult;
use crate::projection::normalize_identity;

/// 一次失败或退避写入（Python `DownloadFailureWrite`）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DownloadFailureWrite {
    /// 资源指纹（唯一键）。
    pub fingerprint: String,
    /// 本次失败时间文本（写入 `last_failed_at`，新记录同时写 `first_failed_at`）。
    pub failed_at: String,
    /// 冷却结束时间文本。
    pub next_retry_at: String,
    /// 媒体类型文本（`type` 列）。
    pub media_type: Option<String>,
    /// 标准媒体标题。
    pub title: Option<String>,
    /// 发行年份。
    pub year: Option<String>,
    /// 媒体来源（写入前与 `media_id` 一起规范成对）。
    pub media_source: Option<String>,
    /// 来源原生标识。
    pub media_id: Option<String>,
    /// 季号或季范围文本。
    pub seasons: Option<String>,
    /// 集号或集范围文本。
    pub episodes: Option<String>,
    /// 站点主键。
    pub site: Option<i32>,
    /// 站点名称。
    pub site_name: Option<String>,
    /// 种子资源键（不含敏感链接）。
    pub torrent_id: Option<String>,
    /// 种子标题。
    pub torrent_name: Option<String>,
    /// 种子大小（字节）。
    pub torrent_size: Option<f64>,
    /// 下载器名称。
    pub downloader: Option<String>,
    /// 业务来源。
    pub source: Option<String>,
    /// 跳过原因说明。
    pub error_message: Option<String>,
}

/// 仍在冷却期的记录（Python `DownloadFailureSnapshot`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadFailureSnapshot {
    /// 资源指纹。
    pub fingerprint: String,
    /// 跳过原因说明。
    pub error_message: Option<String>,
    /// 冷却结束时间文本。
    pub next_retry_at: Option<String>,
}

/// `get_active_by_fingerprints`：按指纹查询 `next_retry_at > now_time` 的记录（空指纹忽略并去重；
/// 没有有效指纹时不查库）。
///
/// # Errors
///
/// 数据库错误。
pub async fn get_active_by_fingerprints(
    conn: &mut PgConnection,
    fingerprints: &[String],
    now_time: &str,
) -> HistoryResult<HashMap<String, DownloadFailureSnapshot>> {
    let keys = dedupe_nonempty(fingerprints);
    if keys.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT fingerprint, error_message, next_retry_at FROM downloadfailure \
         WHERE fingerprint = ANY($1) AND next_retry_at > $2",
    )
    .bind(keys)
    .bind(now_time)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .into_iter()
        .filter(|(fingerprint, _, _)| !fingerprint.is_empty())
        .map(|(fingerprint, error_message, next_retry_at)| {
            (
                fingerprint.clone(),
                DownloadFailureSnapshot {
                    fingerprint,
                    error_message,
                    next_retry_at,
                },
            )
        })
        .collect())
}

/// `record_failure`：按指纹新增或更新。新记录 `retry_count = 1` 并写 `first_failed_at`；已有记录整行
/// 覆盖（`first_failed_at` 保留），`retry_count` 在原值（空值按 0）上加一。
///
/// 与 Python 一样先按指纹更新，没有命中才插入，已有记录不会白占自增主键；插入再带
/// `ON CONFLICT (fingerprint) DO UPDATE`，并发记录同一指纹时不会像 Python 那样因唯一约束失败。
///
/// # Errors
///
/// 数据库错误（含媒体身份约束）。
pub async fn record_failure(
    conn: &mut PgConnection,
    failure: &DownloadFailureWrite,
) -> HistoryResult<()> {
    let (media_source, media_id) = if failure.media_source.is_none() && failure.media_id.is_none() {
        (None, None)
    } else {
        normalize_identity(failure.media_source.as_deref(), failure.media_id.as_deref())
    };
    sqlx::query(
        "WITH updated AS (UPDATE downloadfailure SET type = $2, title = $3, year = $4, \
         media_source = $5, media_id = $6, seasons = $7, episodes = $8, site = $9, site_name = $10, \
         torrent_id = $11, torrent_name = $12, torrent_size = $13, downloader = $14, source = $15, \
         error_message = $16, retry_count = COALESCE(retry_count, 0) + 1, last_failed_at = $17, \
         next_retry_at = $18 WHERE fingerprint = $1 RETURNING id) \
         INSERT INTO downloadfailure (fingerprint, type, title, year, media_source, media_id, seasons, \
         episodes, site, site_name, torrent_id, torrent_name, torrent_size, downloader, source, \
         error_message, retry_count, first_failed_at, last_failed_at, next_retry_at) SELECT $1, $2, $3, \
         $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, 1, $17, $17, $18 \
         WHERE NOT EXISTS (SELECT 1 FROM updated) \
         ON CONFLICT (fingerprint) DO UPDATE SET type = EXCLUDED.type, title = EXCLUDED.title, \
         year = EXCLUDED.year, media_source = EXCLUDED.media_source, media_id = EXCLUDED.media_id, \
         seasons = EXCLUDED.seasons, episodes = EXCLUDED.episodes, site = EXCLUDED.site, \
         site_name = EXCLUDED.site_name, torrent_id = EXCLUDED.torrent_id, \
         torrent_name = EXCLUDED.torrent_name, torrent_size = EXCLUDED.torrent_size, \
         downloader = EXCLUDED.downloader, source = EXCLUDED.source, \
         error_message = EXCLUDED.error_message, \
         retry_count = COALESCE(downloadfailure.retry_count, 0) + 1, \
         last_failed_at = EXCLUDED.last_failed_at, next_retry_at = EXCLUDED.next_retry_at",
    )
    .bind(&failure.fingerprint)
    .bind(&failure.media_type)
    .bind(&failure.title)
    .bind(&failure.year)
    .bind(media_source)
    .bind(media_id)
    .bind(&failure.seasons)
    .bind(&failure.episodes)
    .bind(failure.site)
    .bind(&failure.site_name)
    .bind(&failure.torrent_id)
    .bind(&failure.torrent_name)
    .bind(failure.torrent_size)
    .bind(&failure.downloader)
    .bind(&failure.source)
    .bind(&failure.error_message)
    .bind(&failure.failed_at)
    .bind(&failure.next_retry_at)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// `delete_by_fingerprints`：删除指定指纹的记录（空指纹忽略并去重），返回行数。
///
/// # Errors
///
/// 数据库错误。
pub async fn delete_by_fingerprints(
    conn: &mut PgConnection,
    fingerprints: &[String],
) -> HistoryResult<u64> {
    let keys = dedupe_nonempty(fingerprints);
    if keys.is_empty() {
        return Ok(0);
    }
    let done = sqlx::query("DELETE FROM downloadfailure WHERE fingerprint = ANY($1)")
        .bind(keys)
        .execute(&mut *conn)
        .await?;
    Ok(done.rows_affected())
}

/// `delete_expired`：按主键顺序删除最多 `limit` 条 `next_retry_at < before_time` 的记录，返回行数。外层重复条件：
/// 选中之后又失败一次、冷却时间已推后的记录不删。
///
/// # Errors
///
/// 数据库错误。
pub async fn delete_expired(
    conn: &mut PgConnection,
    before_time: &str,
    limit: i64,
) -> HistoryResult<u64> {
    let done = sqlx::query(
        "DELETE FROM downloadfailure WHERE id IN (SELECT id FROM downloadfailure \
         WHERE next_retry_at < $1 ORDER BY id LIMIT $2) AND next_retry_at < $1",
    )
    .bind(before_time)
    .bind(limit)
    .execute(&mut *conn)
    .await?;
    Ok(done.rows_affected())
}
