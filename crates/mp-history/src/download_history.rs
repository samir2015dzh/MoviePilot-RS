//! `downloadhistory` 与 `downloadfiles` 表的仓储（Python `app/db/models/downloadhistory.py`、
//! `app/db/oper/downloadhistory.py` 与 `app/db/adapters/history/download.py`）。

use serde_json::Value;
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row};

use crate::error::HistoryResult;
use crate::py::{json_text, parse_json_text};

macro_rules! select_history {
    ($tail:literal) => {
        concat!(
            "SELECT id, path, type, title, year, media_source, media_id, seasons, episodes, image, \
             poster, downloader, download_hash, torrent_name, torrent_description, torrent_site, userid, \
             username, channel, date, note::text AS note, media_category_id, media_category, \
             classification_rule_id, classification_policy_revision, classification_source, \
             episode_group, custom_words FROM downloadhistory ",
            $tail
        )
    };
}

macro_rules! select_files {
    ($tail:literal) => {
        concat!(
            "SELECT id, downloader, download_hash, fullpath, savepath, filepath, torrentname, state \
             FROM downloadfiles ",
            $tail
        )
    };
}

/// 一行下载历史。
#[derive(Debug, Clone, PartialEq, Default)]
#[allow(missing_docs)]
pub struct DownloadHistoryRow {
    pub id: i32,
    pub path: String,
    /// `type` 列。
    pub media_type: String,
    pub title: String,
    pub year: Option<String>,
    pub media_source: Option<String>,
    pub media_id: Option<String>,
    pub seasons: Option<String>,
    pub episodes: Option<String>,
    pub image: Option<String>,
    pub poster: Option<String>,
    pub downloader: Option<String>,
    pub download_hash: Option<String>,
    pub torrent_name: Option<String>,
    pub torrent_description: Option<String>,
    pub torrent_site: Option<String>,
    pub userid: Option<String>,
    pub username: Option<String>,
    pub channel: Option<String>,
    pub date: Option<String>,
    pub note: Option<Value>,
    pub media_category_id: Option<String>,
    pub media_category: Option<String>,
    pub classification_rule_id: Option<String>,
    pub classification_policy_revision: Option<i32>,
    pub classification_source: Option<String>,
    pub episode_group: Option<String>,
    pub custom_words: Option<String>,
}

impl DownloadHistoryRow {
    fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        let note: Option<String> = row.try_get("note")?;
        Ok(Self {
            id: row.try_get("id")?,
            path: row.try_get("path")?,
            media_type: row.try_get("type")?,
            title: row.try_get("title")?,
            year: row.try_get("year")?,
            media_source: row.try_get("media_source")?,
            media_id: row.try_get("media_id")?,
            seasons: row.try_get("seasons")?,
            episodes: row.try_get("episodes")?,
            image: row.try_get("image")?,
            poster: row.try_get("poster")?,
            downloader: row.try_get("downloader")?,
            download_hash: row.try_get("download_hash")?,
            torrent_name: row.try_get("torrent_name")?,
            torrent_description: row.try_get("torrent_description")?,
            torrent_site: row.try_get("torrent_site")?,
            userid: row.try_get("userid")?,
            username: row.try_get("username")?,
            channel: row.try_get("channel")?,
            date: row.try_get("date")?,
            note: parse_json_text(note.as_deref()).filter(|v| !v.is_null()),
            media_category_id: row.try_get("media_category_id")?,
            media_category: row.try_get("media_category")?,
            classification_rule_id: row.try_get("classification_rule_id")?,
            classification_policy_revision: row.try_get("classification_policy_revision")?,
            classification_source: row.try_get("classification_source")?,
            episode_group: row.try_get("episode_group")?,
            custom_words: row.try_get("custom_words")?,
        })
    }
}

/// 一行下载文件。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[allow(missing_docs)]
pub struct DownloadFileRow {
    pub id: i32,
    pub downloader: Option<String>,
    pub download_hash: Option<String>,
    pub fullpath: Option<String>,
    pub savepath: Option<String>,
    pub filepath: Option<String>,
    pub torrentname: Option<String>,
    pub state: i32,
}

impl DownloadFileRow {
    fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            downloader: row.try_get("downloader")?,
            download_hash: row.try_get("download_hash")?,
            fullpath: row.try_get("fullpath")?,
            savepath: row.try_get("savepath")?,
            filepath: row.try_get("filepath")?,
            torrentname: row.try_get("torrentname")?,
            state: row.try_get("state")?,
        })
    }
}

fn histories(rows: &[PgRow]) -> Result<Vec<DownloadHistoryRow>, sqlx::Error> {
    rows.iter().map(DownloadHistoryRow::from_row).collect()
}

fn files(rows: &[PgRow]) -> Result<Vec<DownloadFileRow>, sqlx::Error> {
    rows.iter().map(DownloadFileRow::from_row).collect()
}

/// `async_list_by_page`：可按用户名过滤，`date`、主键倒序分页。
pub async fn list_by_page(
    conn: &mut PgConnection,
    page: i64,
    count: i64,
    username: Option<&str>,
) -> HistoryResult<Vec<DownloadHistoryRow>> {
    let offset = page.saturating_sub(1).saturating_mul(count);
    let found = match username {
        Some(username) => {
            sqlx::query(select_history!(
                "WHERE username = $1 ORDER BY date DESC, id DESC LIMIT $2 OFFSET $3"
            ))
            .bind(username)
            .bind(count)
            .bind(offset)
            .fetch_all(conn)
            .await?
        }
        None => {
            sqlx::query(select_history!(
                "ORDER BY date DESC, id DESC LIMIT $1 OFFSET $2"
            ))
            .bind(count)
            .bind(offset)
            .fetch_all(conn)
            .await?
        }
    };
    Ok(histories(&found)?)
}

/// `async_count`。
pub async fn count(conn: &mut PgConnection, username: Option<&str>) -> HistoryResult<i64> {
    Ok(match username {
        Some(username) => {
            sqlx::query_scalar("SELECT count(id) FROM downloadhistory WHERE username = $1")
                .bind(username)
                .fetch_one(conn)
                .await?
        }
        None => {
            sqlx::query_scalar("SELECT count(id) FROM downloadhistory")
                .fetch_one(conn)
                .await?
        }
    })
}

/// 按主键读取。
pub async fn get(conn: &mut PgConnection, id: i32) -> HistoryResult<Option<DownloadHistoryRow>> {
    let row = sqlx::query(select_history!("WHERE id = $1"))
        .bind(id)
        .fetch_optional(conn)
        .await?;
    Ok(row.as_ref().map(DownloadHistoryRow::from_row).transpose()?)
}

/// `get_by_hash`：最新一条（`date`、主键倒序）。
pub async fn get_by_hash(
    conn: &mut PgConnection,
    download_hash: &str,
) -> HistoryResult<Option<DownloadHistoryRow>> {
    let row = sqlx::query(select_history!(
        "WHERE download_hash = $1 ORDER BY date DESC, id DESC LIMIT 1"
    ))
    .bind(download_hash)
    .fetch_optional(conn)
    .await?;
    Ok(row.as_ref().map(DownloadHistoryRow::from_row).transpose()?)
}

/// `get_by_hashes`：按请求顺序返回每个哈希的最新历史（去重、忽略空值，可限定下载器）。
pub async fn get_by_hashes(
    conn: &mut PgConnection,
    download_hashes: &[String],
    downloader: Option<&str>,
) -> HistoryResult<Vec<DownloadHistoryRow>> {
    let mut normalized: Vec<String> = Vec::new();
    for hash in download_hashes {
        if !hash.is_empty() && !normalized.contains(hash) {
            normalized.push(hash.clone());
        }
    }
    if normalized.is_empty() {
        return Ok(Vec::new());
    }
    let found = match downloader {
        Some(downloader) => {
            sqlx::query(select_history!(
                "WHERE download_hash = ANY($1) AND downloader = $2 \
                 ORDER BY download_hash, date DESC, id DESC"
            ))
            .bind(&normalized)
            .bind(downloader)
            .fetch_all(conn)
            .await?
        }
        None => {
            sqlx::query(select_history!(
                "WHERE download_hash = ANY($1) ORDER BY download_hash, date DESC, id DESC"
            ))
            .bind(&normalized)
            .fetch_all(conn)
            .await?
        }
    };
    let found = histories(&found)?;
    let mut latest: Vec<DownloadHistoryRow> = Vec::new();
    for hash in &normalized {
        if let Some(row) = found
            .iter()
            .find(|row| row.download_hash.as_deref() == Some(hash.as_str()))
        {
            latest.push(row.clone());
        }
    }
    Ok(latest)
}

/// `get_by_path`：同一路径主键最大的一条。
pub async fn get_by_path(
    conn: &mut PgConnection,
    path: &str,
) -> HistoryResult<Option<DownloadHistoryRow>> {
    let row = sqlx::query(select_history!("WHERE path = $1 ORDER BY id DESC LIMIT 1"))
        .bind(path)
        .fetch_optional(conn)
        .await?;
    Ok(row.as_ref().map(DownloadHistoryRow::from_row).transpose()?)
}

/// `get_by_media_identity`：空来源或空白标识时为空列表。
pub async fn get_by_media_identity(
    conn: &mut PgConnection,
    media_source: &str,
    media_id: &str,
) -> HistoryResult<Vec<DownloadHistoryRow>> {
    let media_id = crate::py::strip(media_id);
    if media_source.is_empty() || media_id.is_empty() {
        return Ok(Vec::new());
    }
    let found = sqlx::query(select_history!("WHERE media_source = $1 AND media_id = $2"))
        .bind(media_source)
        .bind(media_id)
        .fetch_all(conn)
        .await?;
    Ok(histories(&found)?)
}

/// 新增下载历史的列值（`DownloadHistoryWrite.to_payload()`）；`note` 的 `None` 写入 JSON `null`。
#[derive(Debug, Clone, PartialEq, Default)]
#[allow(missing_docs)]
pub struct DownloadHistoryWrite {
    pub path: String,
    /// `type` 列。
    pub media_type: String,
    pub title: String,
    pub year: Option<String>,
    pub media_source: Option<String>,
    pub media_id: Option<String>,
    pub seasons: Option<String>,
    pub episodes: Option<String>,
    pub image: Option<String>,
    pub poster: Option<String>,
    pub downloader: Option<String>,
    pub download_hash: Option<String>,
    pub torrent_name: Option<String>,
    pub torrent_description: Option<String>,
    pub torrent_site: Option<String>,
    pub userid: Option<String>,
    pub username: Option<String>,
    pub channel: Option<String>,
    pub date: Option<String>,
    pub note: Option<Value>,
    pub media_category_id: Option<String>,
    pub media_category: Option<String>,
    pub classification_rule_id: Option<String>,
    pub classification_policy_revision: Option<i32>,
    pub classification_source: Option<String>,
    pub episode_group: Option<String>,
    pub custom_words: Option<String>,
}

/// 新增下载文件的列值（`DownloadFileWrite.to_payload()`，`state` 默认 1）。
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(missing_docs)]
pub struct DownloadFileWrite {
    pub downloader: Option<String>,
    pub download_hash: Option<String>,
    pub fullpath: Option<String>,
    pub savepath: Option<String>,
    pub filepath: Option<String>,
    pub torrentname: Option<String>,
    pub state: i32,
}

impl Default for DownloadFileWrite {
    fn default() -> Self {
        Self {
            downloader: None,
            download_hash: None,
            fullpath: None,
            savepath: None,
            filepath: None,
            torrentname: None,
            state: 1,
        }
    }
}

/// `add`：在调用方事务中新增历史与关联文件，返回历史主键。
pub async fn add(
    conn: &mut PgConnection,
    history: &DownloadHistoryWrite,
    file_items: &[DownloadFileWrite],
) -> HistoryResult<i32> {
    let note = json_text(Some(history.note.as_ref().unwrap_or(&Value::Null)));
    let id: i32 = sqlx::query_scalar(
        "INSERT INTO downloadhistory (path, type, title, year, media_source, media_id, seasons, \
         episodes, image, poster, downloader, download_hash, torrent_name, torrent_description, \
         torrent_site, userid, username, channel, date, note, media_category_id, media_category, \
         classification_rule_id, classification_policy_revision, classification_source, episode_group, \
         custom_words, owner_identity) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, \
         $17, $18, $19, $20::json, $21, $22, $23, $24, $25, $26, $27, \
         (SELECT min(NULLIF(notification_identity, '')) FROM \"user\" WHERE name = $17 HAVING count(*) = 1)) \
         RETURNING id",
    )
    .bind(&history.path)
    .bind(&history.media_type)
    .bind(&history.title)
    .bind(&history.year)
    .bind(&history.media_source)
    .bind(&history.media_id)
    .bind(&history.seasons)
    .bind(&history.episodes)
    .bind(&history.image)
    .bind(&history.poster)
    .bind(&history.downloader)
    .bind(&history.download_hash)
    .bind(&history.torrent_name)
    .bind(&history.torrent_description)
    .bind(&history.torrent_site)
    .bind(&history.userid)
    .bind(&history.username)
    .bind(&history.channel)
    .bind(&history.date)
    .bind(note)
    .bind(&history.media_category_id)
    .bind(&history.media_category)
    .bind(&history.classification_rule_id)
    .bind(history.classification_policy_revision)
    .bind(&history.classification_source)
    .bind(&history.episode_group)
    .bind(&history.custom_words)
    .fetch_one(&mut *conn)
    .await?;
    for item in file_items {
        sqlx::query(
            "INSERT INTO downloadfiles (downloader, download_hash, fullpath, savepath, filepath, \
             torrentname, state) VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(&item.downloader)
        .bind(&item.download_hash)
        .bind(&item.fullpath)
        .bind(&item.savepath)
        .bind(&item.filepath)
        .bind(&item.torrentname)
        .bind(item.state)
        .execute(&mut *conn)
        .await?;
    }
    Ok(id)
}

/// `stage_delete_history`。
pub async fn delete_history(conn: &mut PgConnection, id: i64) -> HistoryResult<u64> {
    let Ok(id) = i32::try_from(id) else {
        return Ok(0);
    };
    Ok(sqlx::query("DELETE FROM downloadhistory WHERE id = $1")
        .bind(id)
        .execute(conn)
        .await?
        .rows_affected())
}

/// `get_files_by_hash`：可按状态过滤。
pub async fn get_files_by_hash(
    conn: &mut PgConnection,
    download_hash: &str,
    state: Option<i32>,
) -> HistoryResult<Vec<DownloadFileRow>> {
    let found = match state {
        Some(state) => {
            sqlx::query(select_files!("WHERE download_hash = $1 AND state = $2"))
                .bind(download_hash)
                .bind(state)
                .fetch_all(conn)
                .await?
        }
        None => {
            sqlx::query(select_files!("WHERE download_hash = $1"))
                .bind(download_hash)
                .fetch_all(conn)
                .await?
        }
    };
    Ok(files(&found)?)
}

/// `get_file_by_fullpath`：主键最大的一条。
pub async fn get_file_by_fullpath(
    conn: &mut PgConnection,
    fullpath: &str,
) -> HistoryResult<Option<DownloadFileRow>> {
    let row = sqlx::query(select_files!(
        "WHERE fullpath = $1 ORDER BY id DESC LIMIT 1"
    ))
    .bind(fullpath)
    .fetch_optional(conn)
    .await?;
    Ok(row.as_ref().map(DownloadFileRow::from_row).transpose()?)
}

/// `get_files_by_fullpath`：主键倒序的全部记录。
pub async fn get_files_by_fullpath(
    conn: &mut PgConnection,
    fullpath: &str,
) -> HistoryResult<Vec<DownloadFileRow>> {
    let found = sqlx::query(select_files!("WHERE fullpath = $1 ORDER BY id DESC"))
        .bind(fullpath)
        .fetch_all(conn)
        .await?;
    Ok(files(&found)?)
}

/// `get_files_by_savepath`。
pub async fn get_files_by_savepath(
    conn: &mut PgConnection,
    savepath: &str,
) -> HistoryResult<Vec<DownloadFileRow>> {
    let found = sqlx::query(select_files!("WHERE savepath = $1"))
        .bind(savepath)
        .fetch_all(conn)
        .await?;
    Ok(files(&found)?)
}

/// `stage_delete_file_by_fullpath`：把仍有效的下载文件标记为已删除（`state` 1 → 0），不删行。
pub async fn mark_file_deleted(conn: &mut PgConnection, fullpath: &str) -> HistoryResult<u64> {
    Ok(
        sqlx::query("UPDATE downloadfiles SET state = 0 WHERE fullpath = $1 AND state = 1")
            .bind(fullpath)
            .execute(conn)
            .await?
            .rows_affected(),
    )
}
