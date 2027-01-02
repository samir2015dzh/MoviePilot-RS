//! `transferhistory` 表的仓储（Python `app/db/models/transferhistory.py` 与
//! `app/db/oper/transferhistory.py`）。
//!
//! 所有函数只在调用方给出的连接（通常是事务）里执行，不提交；SQL 条件、排序与分页和 Python 版
//! 生成的语句一致。`json` 列按原始文本读取，Python `None` 写成 JSON `null`、未赋值的列写 SQL `NULL`。

use mp_storage::instances::StorageSnapshot;
use serde_json::Value;
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Postgres, QueryBuilder, Row};

use crate::error::{HistoryError, HistoryResult};
use crate::feedback::CleanupUpdate;
use crate::py::{json_text, parse_json_text};

/// 读取整行时的列清单（`json` 列取文本）。
pub(crate) const COLUMNS: &str = "id, transfer_task_id, transfer_settlement_revision, origin, \
    registration::text AS registration, src, src_storage, src_fileitem::text AS src_fileitem, dest, \
    dest_storage, dest_fileitem::text AS dest_fileitem, mode, type, media_category_id, category, \
    classification_rule_id, classification_policy_revision, classification_source, title, year, \
    media_source, media_id, seasons, episodes, image, downloader, download_hash, status, errmsg, \
    retry_count, auto_paused, failure_stage, recovery_action, cleanup_status, cleanup_error, date, \
    files::text AS files, episode_group";

macro_rules! select_from {
    ($tail:literal) => {
        concat!(
            "SELECT id, transfer_task_id, transfer_settlement_revision, origin, \
             registration::text AS registration, src, src_storage, src_fileitem::text AS src_fileitem, \
             dest, dest_storage, dest_fileitem::text AS dest_fileitem, mode, type, media_category_id, \
             category, classification_rule_id, classification_policy_revision, classification_source, \
             title, year, media_source, media_id, seasons, episodes, image, downloader, download_hash, \
             status, errmsg, retry_count, auto_paused, failure_stage, recovery_action, cleanup_status, \
             cleanup_error, date, files::text AS files, episode_group FROM transferhistory ",
            $tail
        )
    };
}

/// 一行整理历史（列与表一致；`json` 列的 SQL `NULL` 与 JSON `null` 都读作 `None`）。
#[derive(Debug, Clone, PartialEq, Default)]
#[allow(missing_docs)]
pub struct TransferHistoryRow {
    pub id: i32,
    pub transfer_task_id: Option<String>,
    pub transfer_settlement_revision: Option<i32>,
    pub origin: Option<String>,
    pub registration: Option<Value>,
    pub src: Option<String>,
    pub src_storage: String,
    pub src_fileitem: Option<Value>,
    pub dest: Option<String>,
    pub dest_storage: Option<String>,
    pub dest_fileitem: Option<Value>,
    pub mode: Option<String>,
    /// `type` 列。
    pub media_type: Option<String>,
    pub media_category_id: Option<String>,
    pub category: Option<String>,
    pub classification_rule_id: Option<String>,
    pub classification_policy_revision: Option<i32>,
    pub classification_source: Option<String>,
    pub title: Option<String>,
    pub year: Option<String>,
    pub media_source: Option<String>,
    pub media_id: Option<String>,
    pub seasons: Option<String>,
    pub episodes: Option<String>,
    pub image: Option<String>,
    pub downloader: Option<String>,
    pub download_hash: Option<String>,
    pub status: Option<bool>,
    pub errmsg: Option<String>,
    pub retry_count: Option<i32>,
    pub auto_paused: bool,
    pub failure_stage: Option<String>,
    pub recovery_action: Option<String>,
    pub cleanup_status: Option<String>,
    pub cleanup_error: Option<String>,
    pub date: Option<String>,
    pub files: Option<Value>,
    pub episode_group: Option<String>,
}

fn json_column(row: &PgRow, name: &str) -> Result<Option<Value>, sqlx::Error> {
    let text: Option<String> = row.try_get(name)?;
    Ok(parse_json_text(text.as_deref()).filter(|value| !value.is_null()))
}

impl TransferHistoryRow {
    /// 由 [`COLUMNS`] 查询结果构造。
    pub(crate) fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            transfer_task_id: row.try_get("transfer_task_id")?,
            transfer_settlement_revision: row.try_get("transfer_settlement_revision")?,
            origin: row.try_get("origin")?,
            registration: json_column(row, "registration")?,
            src: row.try_get("src")?,
            src_storage: row.try_get("src_storage")?,
            src_fileitem: json_column(row, "src_fileitem")?,
            dest: row.try_get("dest")?,
            dest_storage: row.try_get("dest_storage")?,
            dest_fileitem: json_column(row, "dest_fileitem")?,
            mode: row.try_get("mode")?,
            media_type: row.try_get("type")?,
            media_category_id: row.try_get("media_category_id")?,
            category: row.try_get("category")?,
            classification_rule_id: row.try_get("classification_rule_id")?,
            classification_policy_revision: row.try_get("classification_policy_revision")?,
            classification_source: row.try_get("classification_source")?,
            title: row.try_get("title")?,
            year: row.try_get("year")?,
            media_source: row.try_get("media_source")?,
            media_id: row.try_get("media_id")?,
            seasons: row.try_get("seasons")?,
            episodes: row.try_get("episodes")?,
            image: row.try_get("image")?,
            downloader: row.try_get("downloader")?,
            download_hash: row.try_get("download_hash")?,
            status: row.try_get("status")?,
            errmsg: row.try_get("errmsg")?,
            retry_count: row.try_get("retry_count")?,
            auto_paused: row.try_get("auto_paused")?,
            failure_stage: row.try_get("failure_stage")?,
            recovery_action: row.try_get("recovery_action")?,
            cleanup_status: row.try_get("cleanup_status")?,
            cleanup_error: row.try_get("cleanup_error")?,
            date: row.try_get("date")?,
            files: json_column(row, "files")?,
            episode_group: row.try_get("episode_group")?,
        })
    }
}

fn rows(rows: &[PgRow]) -> Result<Vec<TransferHistoryRow>, sqlx::Error> {
    rows.iter().map(TransferHistoryRow::from_row).collect()
}

/// 按主键读取。
pub async fn get(conn: &mut PgConnection, id: i32) -> HistoryResult<Option<TransferHistoryRow>> {
    let row = sqlx::query(select_from!("WHERE id = $1"))
        .bind(id)
        .fetch_optional(conn)
        .await?;
    Ok(row.as_ref().map(TransferHistoryRow::from_row).transpose()?)
}

/// 按主键读取；主键超出 `int4` 时视为不存在（Python 会因整数溢出报数据库错误）。
pub async fn get_i64(
    conn: &mut PgConnection,
    id: i64,
) -> HistoryResult<Option<TransferHistoryRow>> {
    match i32::try_from(id) {
        Ok(id) => get(conn, id).await,
        Err(_) => Ok(None),
    }
}

/// `get_by_src`：源路径（及非空存储）最新一条，按主键倒序。
pub async fn get_by_src(
    conn: &mut PgConnection,
    src: &str,
    storage: Option<&str>,
) -> HistoryResult<Option<TransferHistoryRow>> {
    let row = match storage.filter(|s| !s.is_empty()) {
        Some(storage) => {
            sqlx::query(select_from!(
                "WHERE src = $1 AND src_storage = $2 ORDER BY id DESC LIMIT 1"
            ))
            .bind(src)
            .bind(storage)
            .fetch_optional(conn)
            .await?
        }
        None => {
            sqlx::query(select_from!("WHERE src = $1 ORDER BY id DESC LIMIT 1"))
                .bind(src)
                .fetch_optional(conn)
                .await?
        }
    };
    Ok(row.as_ref().map(TransferHistoryRow::from_row).transpose()?)
}

/// `get_success_by_src`：源路径原样精确匹配的成功记录。
pub async fn get_success_by_src(
    conn: &mut PgConnection,
    src: &str,
    storage: Option<&str>,
) -> HistoryResult<Option<TransferHistoryRow>> {
    let row =
        match storage.filter(|s| !s.is_empty()) {
            Some(storage) => sqlx::query(select_from!(
                "WHERE src = $1 AND status IS true AND src_storage = $2 ORDER BY id DESC LIMIT 1"
            ))
            .bind(src)
            .bind(storage)
            .fetch_optional(conn)
            .await?,
            None => {
                sqlx::query(select_from!(
                    "WHERE src = $1 AND status IS true ORDER BY id DESC LIMIT 1"
                ))
                .bind(src)
                .fetch_optional(conn)
                .await?
            }
        };
    Ok(row.as_ref().map(TransferHistoryRow::from_row).transpose()?)
}

/// `get_by_dest`：目标路径（及非空存储）最新一条。
pub async fn get_by_dest(
    conn: &mut PgConnection,
    dest: &str,
    storage: Option<&str>,
) -> HistoryResult<Option<TransferHistoryRow>> {
    let row = match storage.filter(|s| !s.is_empty()) {
        Some(storage) => {
            sqlx::query(select_from!(
                "WHERE dest = $1 AND dest_storage = $2 ORDER BY id DESC LIMIT 1"
            ))
            .bind(dest)
            .bind(storage)
            .fetch_optional(conn)
            .await?
        }
        None => {
            sqlx::query(select_from!("WHERE dest = $1 ORDER BY id DESC LIMIT 1"))
                .bind(dest)
                .fetch_optional(conn)
                .await?
        }
    };
    Ok(row.as_ref().map(TransferHistoryRow::from_row).transpose()?)
}

/// `get_by_transfer_task_id`：空任务标识直接为 `None`。
pub async fn get_by_transfer_task_id(
    conn: &mut PgConnection,
    task_id: &str,
) -> HistoryResult<Option<TransferHistoryRow>> {
    if task_id.is_empty() {
        return Ok(None);
    }
    let row = sqlx::query(select_from!("WHERE transfer_task_id = $1 LIMIT 1"))
        .bind(task_id)
        .fetch_optional(conn)
        .await?;
    Ok(row.as_ref().map(TransferHistoryRow::from_row).transpose()?)
}

/// `get_by_media_identity`：`type` 为 `None` 时匹配 `type IS NULL`（`SQLAlchemy` `== None`）。
pub async fn get_by_media_identity(
    conn: &mut PgConnection,
    media_source: &str,
    media_id: &str,
    media_type: Option<&str>,
) -> HistoryResult<Option<TransferHistoryRow>> {
    let row = sqlx::query(select_from!(
        "WHERE media_source = $1 AND media_id = $2 AND type IS NOT DISTINCT FROM $3 LIMIT 1"
    ))
    .bind(media_source)
    .bind(media_id)
    .bind(media_type)
    .fetch_optional(conn)
    .await?;
    Ok(row.as_ref().map(TransferHistoryRow::from_row).transpose()?)
}

/// `Path(str(path).replace("\\", "/")).as_posix().rstrip("/") or "/"`。
#[must_use]
pub fn normalize_history_path(path: &str) -> String {
    let replaced = path.replace('\\', "/");
    let posix = mp_storage::pathutil::py_path(&replaced);
    let text = posix.to_string_lossy();
    let trimmed = text.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// LIKE 模式转义（反斜杠、`%`、`_`）。
#[must_use]
pub fn escape_like(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

async fn list_success_by_column(
    conn: &mut PgConnection,
    column: &'static str,
    value: &str,
    storage: Option<&str>,
    recursive: bool,
    move_only: bool,
) -> HistoryResult<Vec<TransferHistoryRow>> {
    let normalized = normalize_history_path(value);
    let mut query = QueryBuilder::<Postgres>::new("SELECT ");
    query.push(COLUMNS);
    query.push(" FROM transferhistory WHERE status IS true");
    if move_only {
        query.push(" AND (mode LIKE '%' || 'move' || '%')");
    }
    query.push(" AND (");
    query.push(column).push(" = ").push_bind(normalized.clone());
    if recursive {
        let escaped = escape_like(&normalized);
        let prefix = format!("{}/%", escaped.trim_end_matches('/'));
        query
            .push(" OR ")
            .push(column)
            .push(" LIKE ")
            .push_bind(prefix)
            .push(" ESCAPE '\\'");
    }
    query.push(")");
    if let Some(storage) = storage.filter(|s| !s.is_empty()) {
        let storage_column = if column == "src" {
            "src_storage"
        } else {
            "dest_storage"
        };
        query
            .push(" AND ")
            .push(storage_column)
            .push(" = ")
            .push_bind(storage.to_owned());
    }
    let found = query.build().fetch_all(conn).await?;
    Ok(rows(&found)?)
}

/// `list_success_by_src`：源路径规范化后匹配成功记录，`recursive` 时包含其子项。
pub async fn list_success_by_src(
    conn: &mut PgConnection,
    src: &str,
    storage: Option<&str>,
    recursive: bool,
) -> HistoryResult<Vec<TransferHistoryRow>> {
    list_success_by_column(conn, "src", src, storage, recursive, false).await
}

/// `list_success_move_by_dest`：按目标路径匹配成功的移动记录。
pub async fn list_success_move_by_dest(
    conn: &mut PgConnection,
    dest: &str,
    storage: Option<&str>,
    recursive: bool,
) -> HistoryResult<Vec<TransferHistoryRow>> {
    list_success_by_column(conn, "dest", dest, storage, recursive, true).await
}

/// 占用同一目标位置的其他成功记录：删除 `row` 的目标文件会误删它的文件。返回其主键，没有时为 `None`。
///
/// 命名模板不含版本信息时，洗版前后两条记录指向同一路径。成功记录只看比自己新的（旧文件已被自己覆盖）；失败记录没有
/// 写成目标，任何成功记录都算。空存储的旧记录按本地存储看待。
pub async fn other_target_owner(
    conn: &mut PgConnection,
    row: &TransferHistoryRow,
    snapshot: &StorageSnapshot,
) -> HistoryResult<Option<i32>> {
    let Some(dest) = row.dest.as_deref().filter(|dest| !dest.is_empty()) else {
        return Ok(None);
    };
    let storage = row.dest_storage.as_deref().filter(|s| !s.is_empty());
    let storages = snapshot.get_aliases(storage.unwrap_or(mp_storage::fileitem::LOCAL));
    Ok(sqlx::query_scalar(
        "SELECT id FROM transferhistory WHERE dest = $1 AND id <> $2 AND status IS true \
         AND COALESCE(NULLIF(dest_storage, ''), 'local') = ANY($3) \
         AND (NOT $4 OR (COALESCE(date, ''), id) > ($5, $2)) ORDER BY id DESC LIMIT 1",
    )
    .bind(dest)
    .bind(row.id)
    .bind(storages)
    .bind(row.status.unwrap_or(false))
    .bind(row.date.as_deref().unwrap_or_default())
    .fetch_optional(conn)
    .await?)
}

/// `list_by_hash`：同一下载任务的全部历史。
pub async fn list_by_hash(
    conn: &mut PgConnection,
    download_hash: &str,
) -> HistoryResult<Vec<TransferHistoryRow>> {
    let found = sqlx::query(select_from!("WHERE download_hash = $1"))
        .bind(download_hash)
        .fetch_all(conn)
        .await?;
    Ok(rows(&found)?)
}

/// `list_by_date`：某时间之后的历史，主键倒序。
pub async fn list_by_date(
    conn: &mut PgConnection,
    date: &str,
) -> HistoryResult<Vec<TransferHistoryRow>> {
    let found = sqlx::query(select_from!("WHERE date > $1 ORDER BY id DESC"))
        .bind(date)
        .fetch_all(conn)
        .await?;
    Ok(rows(&found)?)
}

/// 标题筛选：`wildcard` 为真时模式原样使用并声明反斜杠转义，否则两侧加 `%`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TitleFilter {
    /// LIKE 模式。
    pub pattern: String,
    /// 是否为 glob 转换来的模式。
    pub wildcard: bool,
}

/// 列表筛选条件。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListFilter {
    /// 标题或路径筛选。
    pub title: Option<TitleFilter>,
    /// 成功或失败。
    pub status: Option<bool>,
    /// 来源（`external`）。
    pub origin: Option<String>,
}

/// 不区分大小写的匹配写法。
///
/// 通用的 `ILIKE` 要先按数据库语言把每一行转成小写，是整次搜索最慢的一步。汉字没有大小写，直接 `LIKE`；字母只有
/// ASCII 时按 ASCII 折叠；其余文字才用通用写法。三者结果相同。
fn matcher(pattern: &str) -> &'static str {
    let cased = |c: char| !c.to_lowercase().eq([c]) || !c.to_uppercase().eq([c]);
    if !pattern.chars().any(cased) {
        " LIKE "
    } else if pattern.chars().all(|c| c.is_ascii() || !cased(c)) {
        " COLLATE \"C\" ILIKE "
    } else {
        " ILIKE "
    }
}

fn push_filter(query: &mut QueryBuilder<Postgres>, filter: &ListFilter) {
    query.push(" WHERE true");
    if let Some(title) = &filter.title {
        let (pattern, escape) = if title.wildcard {
            (title.pattern.clone(), " ESCAPE '\\'")
        } else {
            (format!("%{}%", title.pattern), "")
        };
        let operator = matcher(&pattern);
        for (lead, column) in [(" AND (", "title"), (" OR ", "src"), (" OR ", "dest")] {
            query.push(lead).push(column).push(operator);
            query.push_bind(pattern.clone()).push(escape);
        }
        query.push(")");
    }
    if let Some(status) = filter.status {
        query.push(" AND status = ").push_bind(status);
    }
    if let Some(origin) = &filter.origin {
        query.push(" AND origin = ").push_bind(origin.clone());
    }
}

/// `list_by_title` / `list_by_page`：按 `date` 倒序分页；`count` 为负数时不分页。
pub async fn list(
    conn: &mut PgConnection,
    filter: &ListFilter,
    page: i64,
    count: i64,
) -> HistoryResult<Vec<TransferHistoryRow>> {
    let mut query = QueryBuilder::<Postgres>::new("SELECT ");
    query.push(COLUMNS).push(" FROM transferhistory");
    push_filter(&mut query, filter);
    // 整季入库时很多记录同一秒，只按时间排会让翻页时重复或漏掉。
    query.push(" ORDER BY date DESC, id DESC");
    if count >= 0 {
        query
            .push(" LIMIT ")
            .push_bind(count)
            .push(" OFFSET ")
            .push_bind(page.saturating_sub(1).saturating_mul(count));
    }
    let found = query.build().fetch_all(conn).await?;
    Ok(rows(&found)?)
}

/// 带筛选的一页与总数：标题筛选要扫全表，两者在同一遍里得出。
pub async fn search(
    conn: &mut PgConnection,
    filter: &ListFilter,
    page: i64,
    count: i64,
) -> HistoryResult<(Vec<TransferHistoryRow>, i64)> {
    let mut query = QueryBuilder::<Postgres>::new(
        "WITH hit AS MATERIALIZED (SELECT id AS hit_id, date AS hit_date FROM transferhistory",
    );
    push_filter(&mut query, filter);
    query.push("), page AS (SELECT * FROM hit ORDER BY hit_date DESC, hit_id DESC");
    if count >= 0 {
        query
            .push(" LIMIT ")
            .push_bind(count)
            .push(" OFFSET ")
            .push_bind(page.saturating_sub(1).saturating_mul(count));
    }
    query
        .push(") SELECT (SELECT count(*) FROM hit) AS total, ")
        .push(COLUMNS)
        .push(
            " FROM (SELECT 1) AS one LEFT JOIN (page JOIN transferhistory ON id = hit_id) ON true \
             ORDER BY hit_date DESC, hit_id DESC",
        );
    let mut found = query.build().fetch_all(conn).await?;
    let total = match found.first() {
        Some(row) => row.try_get("total")?,
        None => 0,
    };
    // 这一页没有记录时只剩带总数的空行。
    if found.len() == 1 && found[0].try_get::<Option<i32>, _>("id")?.is_none() {
        found.clear();
    }
    Ok((rows(&found)?, total))
}

/// `count` / `count_by_title`。
pub async fn count(conn: &mut PgConnection, filter: &ListFilter) -> HistoryResult<i64> {
    let mut query = QueryBuilder::<Postgres>::new("SELECT count(id) FROM transferhistory");
    push_filter(&mut query, filter);
    Ok(query.build_query_scalar::<i64>().fetch_one(conn).await?)
}

/// `statistic`：`date >= since` 的记录按日期前 10 个字符分组计数（顺序由数据库决定）。
pub async fn statistic(conn: &mut PgConnection, since: &str) -> HistoryResult<Vec<(String, i64)>> {
    let found = sqlx::query(
        "SELECT anon_1.date, count(anon_1.id) AS count FROM (SELECT substr(transferhistory.date, 1, 10) \
         AS date, transferhistory.id AS id FROM transferhistory WHERE transferhistory.date >= $1) AS anon_1 \
         GROUP BY anon_1.date",
    )
    .bind(since)
    .fetch_all(conn)
    .await?;
    found
        .iter()
        .map(|row| {
            Ok((
                row.try_get::<Option<String>, _>("date")?
                    .unwrap_or_default(),
                row.try_get::<i64, _>("count")?,
            ))
        })
        .collect::<Result<_, sqlx::Error>>()
        .map_err(HistoryError::from)
}

/// 当月成功的电影、电视剧各有多少部（按身份去重）。
pub async fn monthly_titles(
    conn: &mut PgConnection,
    month_start: &str,
    next_month_start: &str,
) -> HistoryResult<(i64, i64)> {
    Ok(sqlx::query_as(
        "SELECT count(*) FILTER (WHERE type = '电影'), count(*) FILTER (WHERE type = '电视剧') \
         FROM (SELECT DISTINCT type, coalesce(media_source, ''), coalesce(media_id, ''), \
         coalesce(title, ''), coalesce(year, '') FROM transferhistory \
         WHERE status IS true AND date >= $1 AND date < $2 AND type IN ('电影', '电视剧')) AS titles",
    )
    .bind(month_start)
    .bind(next_month_start)
    .fetch_one(conn)
    .await?)
}

/// 当月成功的电视剧记录按 `episodes` 分组：（`episodes`，文件清单，记录数）；集数里有数字时用不到文件清单，不读取。
pub async fn monthly_episodes(
    conn: &mut PgConnection,
    month_start: &str,
    next_month_start: &str,
) -> HistoryResult<Vec<(Option<String>, Option<Value>, i64)>> {
    let found: Vec<(Option<String>, Option<String>, i64)> = sqlx::query_as(
        "SELECT episodes, files, count(*) FROM (SELECT episodes, \
         CASE WHEN episodes ~ '[0-9]' THEN NULL ELSE files::text END AS files FROM transferhistory \
         WHERE status IS true AND date >= $1 AND date < $2 AND type = '电视剧') AS rows \
         GROUP BY episodes, files",
    )
    .bind(month_start)
    .bind(next_month_start)
    .fetch_all(conn)
    .await?;
    Ok(found
        .into_iter()
        .map(|(episodes, files, count)| {
            let files = files.and_then(|text| serde_json::from_str(&text).ok());
            (episodes, files, count)
        })
        .collect())
}

/// 新写入一行整理历史需要的全部列（`TransferHistoryWrite.to_payload()` 加上 `date`）。
///
/// `json` 列的 `None` 写入 JSON `null`（Python 显式传入 `None`）；`origin`、`registration`
/// 与任务映射不在写入命令中，保持 SQL `NULL`。
#[derive(Debug, Clone, PartialEq, Default)]
#[allow(missing_docs)]
pub struct TransferHistoryWrite {
    pub src: String,
    pub src_storage: Option<String>,
    pub src_fileitem: Option<Value>,
    pub dest: Option<String>,
    pub dest_storage: Option<String>,
    pub dest_fileitem: Option<Value>,
    pub mode: Option<String>,
    /// `type` 列。
    pub media_type: Option<String>,
    pub media_category_id: Option<String>,
    pub category: Option<String>,
    pub classification_rule_id: Option<String>,
    pub classification_policy_revision: Option<i32>,
    pub classification_source: Option<String>,
    pub title: Option<String>,
    pub year: Option<String>,
    pub media_source: Option<String>,
    pub media_id: Option<String>,
    pub seasons: Option<String>,
    pub episodes: Option<String>,
    pub image: Option<String>,
    pub downloader: Option<String>,
    pub download_hash: Option<String>,
    pub status: bool,
    pub errmsg: Option<String>,
    pub failure_stage: Option<String>,
    pub recovery_action: Option<String>,
    pub retry_count: Option<i32>,
    pub auto_paused: bool,
    pub cleanup_status: Option<String>,
    pub cleanup_error: Option<String>,
    pub files: Option<Value>,
    pub episode_group: Option<String>,
}

impl TransferHistoryWrite {
    /// 新建成功写入（`status` 为真，其余为空）。
    #[must_use]
    pub fn new(src: impl Into<String>) -> Self {
        Self {
            src: src.into(),
            status: true,
            ..Self::default()
        }
    }

    fn storage(&self) -> String {
        self.src_storage
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "local".to_owned())
    }
}

fn json_or_null(value: Option<&Value>) -> String {
    json_text(Some(value.unwrap_or(&Value::Null))).unwrap_or_else(|| "null".to_owned())
}

async fn insert_write(
    conn: &mut PgConnection,
    write: &TransferHistoryWrite,
    src_storage: &str,
    date: &str,
    task: Option<(&str, i32)>,
) -> HistoryResult<i32> {
    let id: i32 = sqlx::query_scalar(
        "INSERT INTO transferhistory (transfer_task_id, transfer_settlement_revision, src, src_storage, \
         src_fileitem, dest, dest_storage, dest_fileitem, mode, type, media_category_id, category, \
         classification_rule_id, classification_policy_revision, classification_source, title, year, \
         media_source, media_id, seasons, episodes, image, downloader, download_hash, status, errmsg, \
         retry_count, auto_paused, failure_stage, recovery_action, cleanup_status, cleanup_error, date, \
         files, episode_group) VALUES ($1, $2, $3, $4, $5::json, $6, $7, $8::json, $9, $10, $11, $12, \
         $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, $23, $24, $25, $26, $27, $28, $29, $30, $31, \
         $32, $33, $34::json, $35) RETURNING id",
    )
    .bind(task.map(|(task_id, _)| task_id))
    .bind(task.map(|(_, revision)| revision))
    .bind(&write.src)
    .bind(src_storage)
    .bind(json_or_null(write.src_fileitem.as_ref()))
    .bind(&write.dest)
    .bind(&write.dest_storage)
    .bind(json_or_null(write.dest_fileitem.as_ref()))
    .bind(&write.mode)
    .bind(&write.media_type)
    .bind(&write.media_category_id)
    .bind(&write.category)
    .bind(&write.classification_rule_id)
    .bind(write.classification_policy_revision)
    .bind(&write.classification_source)
    .bind(&write.title)
    .bind(&write.year)
    .bind(&write.media_source)
    .bind(&write.media_id)
    .bind(&write.seasons)
    .bind(&write.episodes)
    .bind(&write.image)
    .bind(&write.downloader)
    .bind(&write.download_hash)
    .bind(write.status)
    .bind(&write.errmsg)
    .bind(write.retry_count)
    .bind(write.auto_paused)
    .bind(&write.failure_stage)
    .bind(&write.recovery_action)
    .bind(&write.cleanup_status)
    .bind(&write.cleanup_error)
    .bind(date)
    .bind(json_or_null(write.files.as_ref()))
    .bind(&write.episode_group)
    .fetch_one(conn)
    .await?;
    Ok(id)
}

/// `stage_replace_by_src`：同源存储没有持久任务映射的旧行先删除再插入；存在持久映射时拒绝。
///
/// `date` 由调用方按宿主本地时间给出。
pub async fn replace_by_src(
    conn: &mut PgConnection,
    write: &TransferHistoryWrite,
    date: &str,
) -> HistoryResult<TransferHistoryRow> {
    let storage = write.storage();
    if !write.src.is_empty() {
        let durable: Option<i32> = sqlx::query_scalar(
            "SELECT id FROM transferhistory WHERE src = $1 AND src_storage = $2 \
             AND transfer_task_id IS NOT NULL",
        )
        .bind(&write.src)
        .bind(&storage)
        .fetch_optional(&mut *conn)
        .await?;
        if durable.is_some() {
            return Err(HistoryError::invalid("持久整理回执不能由旧历史写入口覆盖"));
        }
        sqlx::query(
            "DELETE FROM transferhistory WHERE src = $1 AND src_storage = $2 \
             AND transfer_task_id IS NULL",
        )
        .bind(&write.src)
        .bind(&storage)
        .execute(&mut *conn)
        .await?;
    }
    let id = insert_write(conn, write, &storage, date, None).await?;
    get(conn, id)
        .await?
        .ok_or_else(|| HistoryError::invalid("整理历史写入后无法读取"))
}

/// `stage_upsert_by_transfer_task_id`：按任务幂等写终态历史，并维持同源存储只保留一条。
///
/// 已映射同一任务时结算版本必须单调递增；`retain_task_mapping` 为假时写入后清除映射。
pub async fn upsert_by_transfer_task_id(
    conn: &mut PgConnection,
    task_id: &str,
    settlement_revision: i32,
    retain_task_mapping: bool,
    write: &TransferHistoryWrite,
    date: &str,
) -> HistoryResult<TransferHistoryRow> {
    if task_id.is_empty() || settlement_revision <= 0 {
        return Err(HistoryError::invalid("整理历史结算缺少稳定任务或正向版本"));
    }
    if write.src.is_empty() {
        return Err(HistoryError::invalid("整理历史结算缺少源路径"));
    }
    let storage = write.storage();
    let mut existing = get_by_transfer_task_id(&mut *conn, task_id).await?;
    if existing.is_none() {
        let row = sqlx::query(select_from!("WHERE src = $1 AND src_storage = $2 LIMIT 1"))
            .bind(&write.src)
            .bind(&storage)
            .fetch_optional(&mut *conn)
            .await?;
        existing = row.as_ref().map(TransferHistoryRow::from_row).transpose()?;
    }
    let mapping = retain_task_mapping.then_some((task_id, settlement_revision));
    let Some(existing) = existing else {
        let id = insert_write(&mut *conn, write, &storage, date, mapping).await?;
        return get(conn, id)
            .await?
            .ok_or_else(|| HistoryError::invalid("整理历史写入后无法读取"));
    };
    if existing.transfer_task_id.as_deref() == Some(task_id)
        && existing
            .transfer_settlement_revision
            .is_some_and(|previous| settlement_revision <= previous)
    {
        return Err(HistoryError::invalid("整理历史结算版本必须单调递增"));
    }
    sqlx::query(
        "UPDATE transferhistory SET transfer_task_id = $2, transfer_settlement_revision = $3, src = $4, \
         src_storage = $5, src_fileitem = $6::json, dest = $7, dest_storage = $8, dest_fileitem = $9::json, \
         mode = $10, type = $11, media_category_id = $12, category = $13, classification_rule_id = $14, \
         classification_policy_revision = $15, classification_source = $16, title = $17, year = $18, \
         media_source = $19, media_id = $20, seasons = $21, episodes = $22, image = $23, downloader = $24, \
         download_hash = $25, status = $26, errmsg = $27, retry_count = $28, auto_paused = $29, \
         failure_stage = $30, recovery_action = $31, cleanup_status = $32, cleanup_error = $33, date = $34, \
         files = $35::json, episode_group = $36 WHERE id = $1",
    )
    .bind(existing.id)
    .bind(mapping.map(|(task, _)| task))
    .bind(mapping.map(|(_, revision)| revision))
    .bind(&write.src)
    .bind(&storage)
    .bind(json_or_null(write.src_fileitem.as_ref()))
    .bind(&write.dest)
    .bind(&write.dest_storage)
    .bind(json_or_null(write.dest_fileitem.as_ref()))
    .bind(&write.mode)
    .bind(&write.media_type)
    .bind(&write.media_category_id)
    .bind(&write.category)
    .bind(&write.classification_rule_id)
    .bind(write.classification_policy_revision)
    .bind(&write.classification_source)
    .bind(&write.title)
    .bind(&write.year)
    .bind(&write.media_source)
    .bind(&write.media_id)
    .bind(&write.seasons)
    .bind(&write.episodes)
    .bind(&write.image)
    .bind(&write.downloader)
    .bind(&write.download_hash)
    .bind(write.status)
    .bind(&write.errmsg)
    .bind(write.retry_count)
    .bind(write.auto_paused)
    .bind(&write.failure_stage)
    .bind(&write.recovery_action)
    .bind(&write.cleanup_status)
    .bind(&write.cleanup_error)
    .bind(date)
    .bind(json_or_null(write.files.as_ref()))
    .bind(&write.episode_group)
    .execute(&mut *conn)
    .await?;
    get(conn, existing.id)
        .await?
        .ok_or_else(|| HistoryError::invalid("整理历史写入后无法读取"))
}

/// `stage_bind_settlement`：复用已有成功历史并清除失败任务映射，不改写业务字段。
pub async fn bind_settlement(
    conn: &mut PgConnection,
    src: &str,
    storage: Option<&str>,
) -> HistoryResult<Option<TransferHistoryRow>> {
    let Some(history) = get_success_by_src(&mut *conn, src, storage).await? else {
        return Ok(None);
    };
    clear_task_mapping(&mut *conn, history.id).await?;
    get(conn, history.id).await
}

/// 外部登记插入的完整列值（`stage_insert_if_source_absent` 的 `values`）。
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub struct RegistrationInsert {
    pub src: String,
    pub src_storage: String,
    pub dest: String,
    pub dest_storage: String,
    pub mode: String,
    pub media_type: String,
    pub title: String,
    pub year: Option<String>,
    pub media_source: String,
    pub media_id: String,
    pub seasons: Option<String>,
    pub episodes: Option<String>,
    pub download_hash: Option<String>,
    pub src_fileitem: Value,
    pub dest_fileitem: Value,
    pub registration: Value,
    pub date: String,
}

/// `stage_insert_if_source_absent`：由 `(src, src_storage)` 唯一约束仲裁插入，冲突时保留原行；
/// 返回当前行与是否新建。`files` 取列默认值 `[]`。
pub async fn insert_if_source_absent(
    conn: &mut PgConnection,
    values: &RegistrationInsert,
) -> HistoryResult<(TransferHistoryRow, bool)> {
    let inserted: Option<i32> = sqlx::query_scalar(
        "INSERT INTO transferhistory (src, src_storage, dest, dest_storage, mode, type, title, year, \
         media_source, media_id, seasons, episodes, download_hash, src_fileitem, dest_fileitem, origin, \
         registration, date, status, transfer_task_id, transfer_settlement_revision, auto_paused, files) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14::json, $15::json, 'external', \
         $16::json, $17, true, NULL, NULL, false, '[]'::json) \
         ON CONFLICT (src, src_storage) DO NOTHING RETURNING id",
    )
    .bind(&values.src)
    .bind(&values.src_storage)
    .bind(&values.dest)
    .bind(&values.dest_storage)
    .bind(&values.mode)
    .bind(&values.media_type)
    .bind(&values.title)
    .bind(&values.year)
    .bind(&values.media_source)
    .bind(&values.media_id)
    .bind(&values.seasons)
    .bind(&values.episodes)
    .bind(&values.download_hash)
    .bind(json_text(Some(&values.src_fileitem)))
    .bind(json_text(Some(&values.dest_fileitem)))
    .bind(json_text(Some(&values.registration)))
    .bind(&values.date)
    .fetch_optional(&mut *conn)
    .await?;
    let row = sqlx::query(select_from!("WHERE src = $1 AND src_storage = $2"))
        .bind(&values.src)
        .bind(&values.src_storage)
        .fetch_one(conn)
        .await?;
    Ok((TransferHistoryRow::from_row(&row)?, inserted.is_some()))
}

/// `stage_delete`：只删除没有持久任务映射的历史。
pub async fn delete_non_durable(conn: &mut PgConnection, id: i32) -> HistoryResult<u64> {
    Ok(
        sqlx::query("DELETE FROM transferhistory WHERE id = $1 AND transfer_task_id IS NULL")
            .bind(id)
            .execute(conn)
            .await?
            .rows_affected(),
    )
}

/// `stage_truncate`：删除全部没有持久任务映射的历史。
pub async fn truncate_non_durable(conn: &mut PgConnection) -> HistoryResult<u64> {
    Ok(
        sqlx::query("DELETE FROM transferhistory WHERE transfer_task_id IS NULL")
            .execute(conn)
            .await?
            .rows_affected(),
    )
}

/// `delete_before`：按 `date`、主键升序分批删除早于给定时间的非持久历史。
pub async fn delete_before(
    conn: &mut PgConnection,
    before: &str,
    limit: Option<i64>,
) -> HistoryResult<u64> {
    let ids: Vec<i32> = sqlx::query_scalar(
        "SELECT id FROM transferhistory WHERE date < $1 AND transfer_task_id IS NULL \
         ORDER BY date ASC, id ASC LIMIT $2",
    )
    .bind(before)
    .bind(limit)
    .fetch_all(&mut *conn)
    .await?;
    if ids.is_empty() {
        return Ok(0);
    }
    Ok(
        sqlx::query("DELETE FROM transferhistory WHERE id = ANY($1)")
            .bind(ids)
            .execute(conn)
            .await?
            .rows_affected(),
    )
}

/// `stage_update_cleanup_status`。
pub async fn update_cleanup_status(
    conn: &mut PgConnection,
    id: i32,
    update: &CleanupUpdate,
) -> HistoryResult<u64> {
    let result =
        match &update.stage_action {
            Some((stage, action)) => {
                sqlx::query(
                    "UPDATE transferhistory SET cleanup_status = $2, cleanup_error = $3, \
                 failure_stage = $4, recovery_action = $5 WHERE id = $1",
                )
                .bind(id)
                .bind(&update.cleanup_status)
                .bind(&update.cleanup_error)
                .bind(stage)
                .bind(action)
                .execute(conn)
                .await?
            }
            None => sqlx::query(
                "UPDATE transferhistory SET cleanup_status = $2, cleanup_error = $3 WHERE id = $1",
            )
            .bind(id)
            .bind(&update.cleanup_status)
            .bind(&update.cleanup_error)
            .execute(conn)
            .await?,
        };
    Ok(result.rows_affected())
}

/// `stage_update_download_hash`。
pub async fn update_download_hash(
    conn: &mut PgConnection,
    id: i32,
    download_hash: Option<&str>,
) -> HistoryResult<u64> {
    Ok(
        sqlx::query("UPDATE transferhistory SET download_hash = $2 WHERE id = $1")
            .bind(id)
            .bind(download_hash)
            .execute(conn)
            .await?
            .rows_affected(),
    )
}

/// `detach_failed_transfer_task`：只解除与指定任务与结算版本精确匹配的映射。
pub async fn detach_failed_transfer_task(
    conn: &mut PgConnection,
    history_id: i32,
    task_id: &str,
    settlement_revision: i32,
) -> HistoryResult<u64> {
    if history_id <= 0 || task_id.is_empty() || settlement_revision <= 0 {
        return Ok(0);
    }
    Ok(sqlx::query(
        "UPDATE transferhistory SET transfer_task_id = NULL, transfer_settlement_revision = NULL \
         WHERE id = $1 AND transfer_task_id = $2 AND transfer_settlement_revision = $3",
    )
    .bind(history_id)
    .bind(task_id)
    .bind(settlement_revision)
    .execute(conn)
    .await?
    .rows_affected())
}

/// 无条件清除一行的任务映射（ORM 把两列置空后刷新）。
pub async fn clear_task_mapping(conn: &mut PgConnection, history_id: i32) -> HistoryResult<u64> {
    Ok(sqlx::query(
        "UPDATE transferhistory SET transfer_task_id = NULL, transfer_settlement_revision = NULL \
         WHERE id = $1",
    )
    .bind(history_id)
    .execute(conn)
    .await?
    .rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_paths_like_python() {
        assert_eq!(normalize_history_path("/a/b/"), "/a/b");
        assert_eq!(normalize_history_path("\\a\\b"), "/a/b");
        assert_eq!(normalize_history_path("/"), "/");
        assert_eq!(normalize_history_path("a//b/./c"), "a/b/c");
    }

    #[test]
    fn escapes_like_wildcards() {
        assert_eq!(escape_like(r"a_b%c\d"), r"a\_b\%c\\d");
    }
}
