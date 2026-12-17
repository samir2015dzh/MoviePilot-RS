//! 历史查询与统计（Python `HistoryQueryService` 与整理历史统计）。

use std::sync::LazyLock;

use jieba_rs::Jieba;
use regex::Regex;
use sqlx::PgConnection;

use crate::clock::{HistoryClock, local_text_at};
use crate::download_history;
use crate::error::HistoryResult;
use crate::projection::{DownloadHistorySnapshot, TransferHistorySnapshot};
use crate::retry::RetryPolicy;
use crate::transfer_history::{self, ListFilter, TitleFilter};

static JIEBA: LazyLock<Jieba> = LazyLock::new(Jieba::new);
static DIGITS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d+").expect("数字正则"));

/// `jieba_cut(text, HMM=False)`：精确模式、不启用 HMM 的分词结果。
#[must_use]
pub fn jieba_cut(text: &str) -> Vec<String> {
    JIEBA
        .cut(text, false)
        .into_iter()
        .map(|token| token.word.to_owned())
        .collect()
}

/// `_glob_to_like`：转义反斜杠、`%`、`_` 后把 `*`、`?` 换成 `%`、`_`。
#[must_use]
pub fn glob_to_like(pattern: &str) -> String {
    transfer_history::escape_like(pattern)
        .replace('*', "%")
        .replace('?', "_")
}

/// 整理历史列表请求。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TransferListQuery {
    /// 标题或路径关键字；为空时不筛选。
    pub title: Option<String>,
    /// 页码。
    pub page: i64,
    /// 每页条数。
    pub count: i64,
    /// 成功或失败。
    pub status: Option<bool>,
    /// 来源。
    pub origin: Option<String>,
}

/// 由关键字生成标题筛选：含 `*`/`?` 时按 glob 转换，否则按分词结果用 `%` 连接。
#[must_use]
pub fn title_filter(title: &str) -> TitleFilter {
    let wildcard = title.contains('*') || title.contains('?');
    TitleFilter {
        pattern: if wildcard {
            glob_to_like(title)
        } else {
            jieba_cut(title).join("%")
        },
        wildcard,
    }
}

/// `list_transfer`：返回当前页快照与筛选后的总数。
pub async fn list_transfer(
    conn: &mut PgConnection,
    policy: &RetryPolicy<'_>,
    query: &TransferListQuery,
) -> HistoryResult<(Vec<TransferHistorySnapshot>, i64)> {
    let filter = ListFilter {
        title: query
            .title
            .as_deref()
            .filter(|t| !t.is_empty())
            .map(title_filter),
        status: query.status,
        origin: query.origin.clone(),
    };
    let (rows, total) = if filter.title.is_some() {
        let total = transfer_history::count(&mut *conn, &filter).await?;
        let rows = transfer_history::list(&mut *conn, &filter, query.page, query.count).await?;
        (rows, total)
    } else {
        let rows = transfer_history::list(&mut *conn, &filter, query.page, query.count).await?;
        let total = transfer_history::count(&mut *conn, &filter).await?;
        (rows, total)
    };
    Ok((
        rows.into_iter()
            .map(|row| TransferHistorySnapshot::project(row, policy))
            .collect(),
        total,
    ))
}

/// `get_transfer`：单条历史快照。
pub async fn get_transfer(
    conn: &mut PgConnection,
    policy: &RetryPolicy<'_>,
    history_id: i64,
) -> HistoryResult<Option<TransferHistorySnapshot>> {
    Ok(transfer_history::get_i64(conn, history_id)
        .await?
        .map(|row| TransferHistorySnapshot::project(row, policy)))
}

/// `list_download`：可限定用户名的下载历史分页。
pub async fn list_download(
    conn: &mut PgConnection,
    page: i64,
    count: i64,
    username: Option<&str>,
) -> HistoryResult<Vec<DownloadHistorySnapshot>> {
    Ok(download_history::list_by_page(conn, page, count, username)
        .await?
        .into_iter()
        .map(DownloadHistorySnapshot::project)
        .collect())
}

/// `count_download`。
pub async fn count_download(conn: &mut PgConnection, username: Option<&str>) -> HistoryResult<i64> {
    download_history::count(conn, username).await
}

/// `async_statistic(days)`：最近 `days` 天按日期分组的整理数量（起点为本地时间 `now - days*86400`）。
pub async fn statistic(
    conn: &mut PgConnection,
    clock: &HistoryClock,
    days: i64,
) -> HistoryResult<Vec<(String, i64)>> {
    let since = clock
        .now()
        .checked_sub(jiff::SignedDuration::from_secs(days.saturating_mul(86400)))
        .unwrap_or_else(|_| clock.now());
    transfer_history::statistic(conn, &local_text_at(since, clock.tz())).await
}

/// 当月电影、电视剧与剧集数量。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MonthlyStatistics {
    /// 电影数（按身份去重）。
    pub movies: i64,
    /// 电视剧数（按身份去重）。
    pub tv_shows: i64,
    /// 剧集数。
    pub episodes: i64,
}

/// `_history_episode_count`：集数字段的范围或个数，否则文件清单条数，否则 1。
#[must_use]
pub fn history_episode_count(episodes: Option<&str>, files: Option<&serde_json::Value>) -> i64 {
    let text = episodes.unwrap_or_default();
    let numbers: Vec<i64> = DIGITS
        .find_iter(text)
        .filter_map(|m| m.as_str().parse::<i64>().ok())
        .collect();
    if numbers.len() >= 2 && text.contains('-') {
        return (numbers[numbers.len() - 1] - numbers[0] + 1).max(1);
    }
    if !numbers.is_empty() {
        let mut unique = numbers.clone();
        unique.sort_unstable();
        unique.dedup();
        return i64::try_from(unique.len()).unwrap_or(i64::MAX);
    }
    match files {
        Some(serde_json::Value::Array(items)) if !items.is_empty() => {
            i64::try_from(items.len()).unwrap_or(i64::MAX)
        }
        _ => 1,
    }
}

/// `monthly_media_statistics`：当月（本地时间）成功整理的电影、电视剧与剧集数量。
pub async fn monthly_media_statistics(
    conn: &mut PgConnection,
    clock: &HistoryClock,
) -> HistoryResult<MonthlyStatistics> {
    let local = clock.now().to_zoned_datetime(clock.tz().clone());
    let (year, month) = (local.year(), local.month());
    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    let start = format!("{year:04}-{month:02}-01");
    let end = format!("{next_year:04}-{next_month:02}-01");
    let rows = transfer_history::monthly_rows(conn, &start, &end).await?;
    let mut movies = std::collections::HashSet::new();
    let mut shows = std::collections::HashSet::new();
    let mut episodes = 0i64;
    for row in rows {
        if row.media_type.as_deref() == Some("电影") {
            movies.insert(row.identity);
            continue;
        }
        shows.insert(row.identity);
        episodes += history_episode_count(row.episodes.as_deref(), row.files.as_ref());
    }
    Ok(MonthlyStatistics {
        movies: i64::try_from(movies.len()).unwrap_or(i64::MAX),
        tv_shows: i64::try_from(shows.len()).unwrap_or(i64::MAX),
        episodes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn converts_globs_and_cuts_titles() {
        assert_eq!(glob_to_like(r"show_100%*.mkv"), r"show\_100\%%.mkv");
        assert_eq!(jieba_cut("流浪地球 2"), ["流浪", "地球", " ", "2"]);
        assert_eq!(title_filter("流浪地球").pattern, "流浪%地球");
    }

    #[test]
    fn counts_episodes_like_python() {
        assert_eq!(history_episode_count(Some("E01-E05"), None), 5);
        assert_eq!(history_episode_count(Some("E05-E01"), None), 1);
        assert_eq!(history_episode_count(Some("E01 E01 E02"), None), 2);
        assert_eq!(history_episode_count(None, Some(&json!(["a", "b"]))), 2);
        assert_eq!(history_episode_count(None, Some(&json!([]))), 1);
    }
}
