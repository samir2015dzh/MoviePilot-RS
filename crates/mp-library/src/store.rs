//! 媒体服务器条目缓存 `mediaserveritem` 的写端（Python `TransactionalMediaServerRepository`）。每次写入各自一个
//! 短事务；查询端见 [`mp_download::existence::MediaServerItemCache`]。

use mp_mediaserver::{MediaServerItem, SeasonEpisodes, model::seasons_value};
use serde_json::Value;
use sqlx::PgPool;

/// 一条待写入的同步条目（Python `MediaServerSyncItem`）。
#[derive(Debug, Clone, PartialEq)]
pub struct SyncItem {
    /// 媒体服务器配置名称（条目里只有类型名，清理与存在性检查都按配置名称隔离）。
    pub server: String,
    /// 归一后的条目类型（`电影`/`电视剧`）。
    pub item_type: String,
    /// 已入库季集。
    pub seasons: Option<SeasonEpisodes>,
    /// 本轮同步时间，用于识别没有更新的陈旧条目。
    pub sync_time: String,
    /// 远端条目。
    pub item: MediaServerItem,
}

/// 写端。
#[derive(Debug, Clone)]
pub struct MediaServerItemStore {
    pool: PgPool,
}

/// 新增与更新共用的列（绑定顺序相同，前两列是条目键）。
const COLUMNS: [&str; 13] = [
    "server",
    "item_id",
    "library",
    "item_type",
    "title",
    "original_title",
    "year",
    "media_source",
    "media_id",
    "path",
    "seasoninfo",
    "note",
    "lst_mod_date",
];

fn placeholder(index: usize) -> String {
    let cast = if matches!(COLUMNS[index], "seasoninfo" | "note") {
        "::text::json"
    } else {
        ""
    };
    format!("${}{cast}", index + 1)
}

fn update_sql() -> String {
    let assignments: Vec<String> = (2..COLUMNS.len())
        .map(|i| {
            let (column, value) = (COLUMNS[i], placeholder(i));
            if column == "note" {
                // SQLAlchemy 不写没有变化的属性：数据库 NULL 读出为 None，新值也是 None 时保持 NULL。
                return format!(
                    "note = CASE WHEN note IS NULL AND ${0} = 'null' THEN NULL ELSE {value} END",
                    i + 1
                );
            }
            if column == "seasoninfo" {
                return format!("seasoninfo = coalesce({value}, seasoninfo)");
            }
            format!("{column} = {value}")
        })
        .collect();
    format!(
        "UPDATE mediaserveritem SET {} WHERE server = $1 AND item_id = $2",
        assignments.join(", ")
    )
}

fn insert_sql() -> String {
    let values: Vec<String> = (0..COLUMNS.len())
        .map(|i| match COLUMNS[i] {
            "seasoninfo" => format!("coalesce({}, '{{}}'::json)", placeholder(i)),
            _ => placeholder(i),
        })
        .collect();
    format!(
        "INSERT INTO mediaserveritem ({}) VALUES ({})",
        COLUMNS.join(", "),
        values.join(", ")
    )
}

impl MediaServerItemStore {
    /// 由连接池构造。
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// 按服务器与条目编号新增或更新；新增时为真。缺少服务器或编号时不写入。
    ///
    /// # Errors
    ///
    /// 数据库错误。
    pub async fn upsert(&self, entry: &SyncItem) -> Result<bool, sqlx::Error> {
        let item = &entry.item;
        let item_id = item.item_id.as_deref().unwrap_or_default();
        if entry.server.is_empty() || item_id.is_empty() {
            return Ok(false);
        }
        let library = item.library.as_ref().map(ToString::to_string);
        let year = item.year.as_ref().map(ToString::to_string);
        // SQLAlchemy 的 JSON 列把 None 写成 JSON null。
        let note = item.note.as_ref().unwrap_or(&Value::Null).to_string();
        let seasons = entry
            .seasons
            .as_ref()
            .map(|seasons| seasons_value(seasons).to_string());
        let mut tx = self.pool.begin().await?;
        for (sql, created) in [(update_sql(), false), (insert_sql(), true)] {
            let done = sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(&entry.server)
                .bind(item_id)
                .bind(library.as_deref())
                .bind(&entry.item_type)
                .bind(item.title.as_deref())
                .bind(item.original_title.as_deref())
                .bind(year.as_deref())
                .bind(item.media_source.map(mp_mediaserver::MediaSource::as_str))
                .bind(item.media_id.as_deref())
                .bind(item.path.as_deref())
                .bind(&seasons)
                .bind(&note)
                .bind(&entry.sync_time)
                .execute(&mut *tx)
                .await?;
            if done.rows_affected() > 0 {
                tx.commit().await?;
                return Ok(created);
            }
        }
        Ok(false)
    }

    /// 删除指定服务器本轮没有更新的条目，返回数量；官方版同步的音乐条目不删。
    ///
    /// # Errors
    ///
    /// 数据库错误。
    pub async fn delete_stale(&self, server: &str, sync_time: &str) -> Result<u64, sqlx::Error> {
        sqlx::query(
            "DELETE FROM mediaserveritem \
             WHERE server = $1 AND (lst_mod_date IS NULL OR lst_mod_date <> $2) \
             AND item_type IS DISTINCT FROM '音乐'",
        )
        .bind(server)
        .bind(sync_time)
        .execute(&self.pool)
        .await
        .map(|done| done.rows_affected())
    }

    /// 删除不属于 `servers`（已启用的服务器）的条目，返回数量；列表为空时全部删除。
    ///
    /// # Errors
    ///
    /// 数据库错误。
    pub async fn delete_excluded_servers(&self, servers: &[String]) -> Result<u64, sqlx::Error> {
        sqlx::query("DELETE FROM mediaserveritem WHERE server IS NULL OR server <> ALL($1::text[])")
            .bind(servers)
            .execute(&self.pool)
            .await
            .map(|done| done.rows_affected())
    }
}
