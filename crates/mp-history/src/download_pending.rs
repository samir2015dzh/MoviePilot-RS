//! 待确认下载记录 `downloadpending` 的仓储（工单 #54；对应 Python `app/db/models/downloadpending.py`、
//! `app/db/oper/downloadpending.py` 与 `app/db/adapters/download.py` 的 `TransactionalDownloadPendingRepository`）。
//!
//! 每个函数接收调用方的连接，事务边界由调用方决定（Python 适配器每个写操作一个短事务，调用方用
//! `pool.begin()` 包一层即等价）。读出的记录投影为 [`DownloadPendingSnapshot`]（Python
//! `_project_pending_snapshot`）：`episodes` 只保留整数，`hashes` 转小写并去掉假值，`payload` 只接受对象，
//! 来源规范化。写入前与 Python 的 `before_insert`/`before_update` 身份钩子相同，把媒体身份规范成对
//! （半对或无效身份两列都清空）。

use serde_json::{Map, Value};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row};

use crate::error::HistoryResult;
use crate::projection::normalize_identity;
use crate::py::{json_text, parse_json_text, py_text};

/// 新增或更新一条待确认记录的完整列值（Python `DownloadPendingWrite`）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DownloadPendingWrite {
    /// 单条待确认提交的稳定唯一键。
    pub pending_key: String,
    /// 媒体级目标键。
    pub target_key: String,
    /// 首次进入待确认状态的时间文本。
    pub submitted_at: String,
    /// 保护窗口截止时间文本。
    pub expires_at: String,
    /// 媒体类型文本（`type` 列）。
    pub media_type: Option<String>,
    /// 标准媒体标题。
    pub title: Option<String>,
    /// 发行年份。
    pub year: Option<String>,
    /// 媒体来源（规范值或别名，写入前规范化）。
    pub media_source: Option<String>,
    /// 来源原生标识。
    pub media_id: Option<String>,
    /// 单季季号。
    pub season: Option<i32>,
    /// 覆盖的目标集号；`None` 写入 JSON `null`。
    pub episodes: Option<Vec<i64>>,
    /// 下载器配置名称。
    pub downloader: Option<String>,
    /// 已知小写种子哈希。
    pub hashes: Vec<String>,
    /// 种子标题。
    pub torrent_name: Option<String>,
    /// 业务来源。
    pub source: Option<String>,
    /// 订阅主键。
    pub subscription_id: Option<i32>,
    /// 脱敏快照；`None` 写入 JSON `null`。
    pub payload: Option<Map<String, Value>>,
    /// 最近核对时间。
    pub last_checked_at: Option<String>,
}

/// 脱离数据库后的只读待确认记录（Python `DownloadPendingSnapshot`）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DownloadPendingSnapshot {
    /// 唯一键。
    pub pending_key: String,
    /// 媒体级目标键。
    pub target_key: String,
    /// 提交时间文本。
    pub submitted_at: String,
    /// 保护窗口截止时间文本。
    pub expires_at: String,
    /// 媒体类型文本。
    pub media_type: Option<String>,
    /// 标准媒体标题。
    pub title: Option<String>,
    /// 发行年份。
    pub year: Option<String>,
    /// 规范化后的媒体来源（无效时为 `None`）。
    pub media_source: Option<String>,
    /// 来源原生标识（原样）。
    pub media_id: Option<String>,
    /// 单季季号。
    pub season: Option<i64>,
    /// 覆盖的目标集号；列不是 JSON 数组时为 `None`。
    pub episodes: Option<Vec<i64>>,
    /// 下载器名称。
    pub downloader: Option<String>,
    /// 小写种子哈希。
    pub hashes: Vec<String>,
    /// 种子标题。
    pub torrent_name: Option<String>,
    /// 业务来源。
    pub source: Option<String>,
    /// 订阅主键。
    pub subscription_id: Option<i64>,
    /// 脱敏快照；列不是 JSON 对象时为 `None`。
    pub payload: Option<Map<String, Value>>,
    /// 最近核对时间。
    pub last_checked_at: Option<String>,
}

/// Python `isinstance(item, int)`：布尔按 0/1 计入，浮点不计入。
pub(crate) fn json_int(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(flag) => Some(i64::from(*flag)),
        Value::Number(number) => number.as_i64(),
        _ => None,
    }
}

/// Python 真值判断（JSON 值）。
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|f| f != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

impl DownloadPendingSnapshot {
    /// 电视剧待确认提交覆盖的季号（Python `covered_seasons`）：单季为 `[season]`，多季整包读快照的
    /// `seasons`，缺失时为空。
    #[must_use]
    pub fn covered_seasons(&self) -> Vec<i64> {
        if let Some(season) = self.season {
            return vec![season];
        }
        match self
            .payload
            .as_ref()
            .and_then(|payload| payload.get("seasons"))
        {
            Some(Value::Array(items)) => items.iter().filter_map(json_int).collect(),
            _ => Vec::new(),
        }
    }

    /// 由写入值投影快照（Python `_snapshot_from_write`，数据库不可用时的进程内降级缓存）。
    #[must_use]
    pub fn from_write(write: &DownloadPendingWrite) -> Self {
        Self {
            pending_key: write.pending_key.clone(),
            target_key: write.target_key.clone(),
            submitted_at: write.submitted_at.clone(),
            expires_at: write.expires_at.clone(),
            media_type: write.media_type.clone(),
            title: write.title.clone(),
            year: write.year.clone(),
            media_source: write.media_source.clone(),
            media_id: write.media_id.clone(),
            season: write.season.map(i64::from),
            episodes: write.episodes.clone(),
            downloader: write.downloader.clone(),
            hashes: write.hashes.clone(),
            torrent_name: write.torrent_name.clone(),
            source: write.source.clone(),
            subscription_id: write.subscription_id.map(i64::from),
            payload: write.payload.clone(),
            last_checked_at: write.last_checked_at.clone(),
        }
    }
}

const COLUMNS: &str = "pending_key, target_key, submitted_at, expires_at, type, title, year, media_source, \
                       media_id, season, episodes::text AS episodes, downloader, hashes::text AS hashes, \
                       torrent_name, source, subscription_id, payload::text AS payload, last_checked_at";

fn project(row: &PgRow) -> HistoryResult<DownloadPendingSnapshot> {
    let episodes = match parse_json_text(row.try_get::<Option<String>, _>("episodes")?.as_deref()) {
        Some(Value::Array(items)) => Some(items.iter().filter_map(json_int).collect()),
        _ => None,
    };
    let hashes = match parse_json_text(row.try_get::<Option<String>, _>("hashes")?.as_deref()) {
        Some(Value::Array(items)) => items
            .iter()
            .filter(|item| truthy(item))
            .map(|item| py_text(item).to_lowercase())
            .collect(),
        _ => Vec::new(),
    };
    let payload = match parse_json_text(row.try_get::<Option<String>, _>("payload")?.as_deref()) {
        Some(Value::Object(map)) => Some(map),
        _ => None,
    };
    let media_source: Option<String> = row.try_get("media_source")?;
    Ok(DownloadPendingSnapshot {
        pending_key: row.try_get("pending_key")?,
        target_key: row.try_get("target_key")?,
        submitted_at: row.try_get("submitted_at")?,
        expires_at: row.try_get("expires_at")?,
        media_type: row.try_get("type")?,
        title: row.try_get("title")?,
        year: row.try_get("year")?,
        media_source: media_source
            .as_deref()
            .and_then(mp_recognize::identity::normalize_source),
        media_id: row.try_get("media_id")?,
        season: row.try_get::<Option<i32>, _>("season")?.map(i64::from),
        episodes,
        downloader: row.try_get("downloader")?,
        hashes,
        torrent_name: row.try_get("torrent_name")?,
        source: row.try_get("source")?,
        subscription_id: row
            .try_get::<Option<i32>, _>("subscription_id")?
            .map(i64::from),
        payload,
        last_checked_at: row.try_get("last_checked_at")?,
    })
}

fn project_all(rows: &[PgRow]) -> HistoryResult<Vec<DownloadPendingSnapshot>> {
    rows.iter().map(project).collect()
}

/// 去掉空串并按首次出现去重（Python `list(dict.fromkeys(key for key in keys if key))`）。
pub(crate) fn dedupe_nonempty<S: AsRef<str>>(keys: &[S]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for key in keys {
        let key = key.as_ref();
        if !key.is_empty() && !out.iter().any(|existing| existing == key) {
            out.push(key.to_owned());
        }
    }
    out
}

/// `list_all`：全部记录，按主键排序。
///
/// # Errors
///
/// 数据库错误。
pub async fn list_all(conn: &mut PgConnection) -> HistoryResult<Vec<DownloadPendingSnapshot>> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM downloadpending ORDER BY id"
    )))
    .fetch_all(&mut *conn)
    .await?;
    project_all(&rows)
}

/// `list_by_target_keys`：按目标键批量查询（空键忽略并去重；没有有效键时不查库），按主键排序。
///
/// # Errors
///
/// 数据库错误。
pub async fn list_by_target_keys(
    conn: &mut PgConnection,
    target_keys: &[String],
) -> HistoryResult<Vec<DownloadPendingSnapshot>> {
    let keys = dedupe_nonempty(target_keys);
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM downloadpending WHERE target_key = ANY($1) ORDER BY id"
    )))
    .bind(keys)
    .fetch_all(&mut *conn)
    .await?;
    project_all(&rows)
}

/// `list_by_subscription_id`：按订阅主键查询，按主键排序；超出 `int4` 的主键视为没有记录。
///
/// # Errors
///
/// 数据库错误。
pub async fn list_by_subscription_id(
    conn: &mut PgConnection,
    subscription_id: i64,
) -> HistoryResult<Vec<DownloadPendingSnapshot>> {
    let Ok(subscription_id) = i32::try_from(subscription_id) else {
        return Ok(Vec::new());
    };
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM downloadpending WHERE subscription_id = $1 ORDER BY id"
    )))
    .bind(subscription_id)
    .fetch_all(&mut *conn)
    .await?;
    project_all(&rows)
}

/// `get_by_key`：按唯一键读取；空键为 `None`。
///
/// # Errors
///
/// 数据库错误。
pub async fn get_by_key(
    conn: &mut PgConnection,
    pending_key: &str,
) -> HistoryResult<Option<DownloadPendingSnapshot>> {
    if pending_key.is_empty() {
        return Ok(None);
    }
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM downloadpending WHERE pending_key = $1 ORDER BY id LIMIT 1"
    )))
    .bind(pending_key)
    .fetch_optional(&mut *conn)
    .await?;
    row.as_ref().map(project).transpose()
}

/// `upsert`：按唯一键新增或整行更新。与 Python 一样先按键更新，没有命中才插入，已有记录不会白占自增
/// 主键；插入再带 `ON CONFLICT (pending_key) DO UPDATE`，并发写同一键时不会像 Python 那样因唯一约束失败。
///
/// # Errors
///
/// 数据库错误。
pub async fn upsert(conn: &mut PgConnection, record: &DownloadPendingWrite) -> HistoryResult<()> {
    let (media_source, media_id) = if record.media_source.is_none() && record.media_id.is_none() {
        (None, None)
    } else {
        normalize_identity(record.media_source.as_deref(), record.media_id.as_deref())
    };
    let episodes = record
        .episodes
        .as_ref()
        .map_or(Value::Null, |items| Value::from(items.clone()));
    let hashes = Value::from(record.hashes.clone());
    let payload = record
        .payload
        .as_ref()
        .map_or(Value::Null, |map| Value::Object(map.clone()));
    sqlx::query(
        "WITH updated AS (UPDATE downloadpending SET target_key = $2, type = $3, title = $4, year = $5, \
         media_source = $6, media_id = $7, season = $8, episodes = $9::json, downloader = $10, \
         hashes = $11::json, torrent_name = $12, source = $13, subscription_id = $14, payload = $15::json, \
         submitted_at = $16, last_checked_at = $17, expires_at = $18 WHERE pending_key = $1 RETURNING id) \
         INSERT INTO downloadpending (pending_key, target_key, type, title, year, media_source, media_id, \
         season, episodes, downloader, hashes, torrent_name, source, subscription_id, payload, \
         submitted_at, last_checked_at, expires_at) SELECT $1, $2, $3, $4, $5, $6, $7, $8, $9::json, $10, \
         $11::json, $12, $13, $14, $15::json, $16, $17, $18 WHERE NOT EXISTS (SELECT 1 FROM updated) \
         ON CONFLICT (pending_key) DO UPDATE SET target_key = EXCLUDED.target_key, type = EXCLUDED.type, \
         title = EXCLUDED.title, year = EXCLUDED.year, media_source = EXCLUDED.media_source, \
         media_id = EXCLUDED.media_id, season = EXCLUDED.season, episodes = EXCLUDED.episodes, \
         downloader = EXCLUDED.downloader, hashes = EXCLUDED.hashes, torrent_name = EXCLUDED.torrent_name, \
         source = EXCLUDED.source, subscription_id = EXCLUDED.subscription_id, payload = EXCLUDED.payload, \
         submitted_at = EXCLUDED.submitted_at, last_checked_at = EXCLUDED.last_checked_at, \
         expires_at = EXCLUDED.expires_at",
    )
    .bind(&record.pending_key)
    .bind(&record.target_key)
    .bind(&record.media_type)
    .bind(&record.title)
    .bind(&record.year)
    .bind(media_source)
    .bind(media_id)
    .bind(record.season)
    .bind(json_text(Some(&episodes)))
    .bind(&record.downloader)
    .bind(json_text(Some(&hashes)))
    .bind(&record.torrent_name)
    .bind(&record.source)
    .bind(record.subscription_id)
    .bind(json_text(Some(&payload)))
    .bind(&record.submitted_at)
    .bind(&record.last_checked_at)
    .bind(&record.expires_at)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// `touch_checked`：只更新最近核对时间，不延长截止时间；空键或记录不存在时不做任何事。
///
/// # Errors
///
/// 数据库错误。
pub async fn touch_checked(
    conn: &mut PgConnection,
    pending_key: &str,
    checked_at: &str,
) -> HistoryResult<()> {
    if pending_key.is_empty() {
        return Ok(());
    }
    sqlx::query("UPDATE downloadpending SET last_checked_at = $2 WHERE pending_key = $1")
        .bind(pending_key)
        .bind(checked_at)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// `delete_by_key`：按唯一键删除，返回行数；空键为 0。
///
/// # Errors
///
/// 数据库错误。
pub async fn delete_by_key(conn: &mut PgConnection, pending_key: &str) -> HistoryResult<u64> {
    if pending_key.is_empty() {
        return Ok(0);
    }
    let done = sqlx::query("DELETE FROM downloadpending WHERE pending_key = $1")
        .bind(pending_key)
        .execute(&mut *conn)
        .await?;
    Ok(done.rows_affected())
}

/// `delete_by_target_key`：按目标键删除，返回行数；空键为 0。
///
/// # Errors
///
/// 数据库错误。
pub async fn delete_by_target_key(conn: &mut PgConnection, target_key: &str) -> HistoryResult<u64> {
    if target_key.is_empty() {
        return Ok(0);
    }
    let done = sqlx::query("DELETE FROM downloadpending WHERE target_key = $1")
        .bind(target_key)
        .execute(&mut *conn)
        .await?;
    Ok(done.rows_affected())
}
