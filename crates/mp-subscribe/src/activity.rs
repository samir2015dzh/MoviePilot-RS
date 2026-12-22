//! `subscribeactivity` 表仓储与生命周期活动（Python `app/db/oper/subscribeactivity.py`、
//! `app/db/adapters/subscriptionactivity.py` 与 `app/application/subscription/activity.py` 的
//! `lifecycle_activity`）。
//!
//! 活动按归属键附着在订阅或完成历史上；两张归属表都不再引用时回收。搜索轮次的累计与展示属于
//! 工单 #78，这里只提供它们需要的读写原语。

use jiff::Timestamp;
use jiff::tz::TimeZone;
use mp_download::records::settlement::{Occurrence, RandomOccurrence};
use serde_json::{Map, Value, json};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, QueryBuilder, Row};

use crate::error::{SubscribeError, SubscribeResult};
use crate::sql::json_text;
use crate::{history, repository};

/// 活动中记录的订阅规则字段（Python `RULE_FIELDS`）。
pub const RULE_FIELDS: [&str; 12] = [
    "include",
    "exclude",
    "quality",
    "resolution",
    "effect",
    "sites",
    "filter_groups",
    "best_version",
    "best_version_full",
    "start_episode",
    "total_episode",
    "custom_words",
];

/// 变更后产生活动的字段（Python `EDIT_FIELDS`），前 12 个与 [`RULE_FIELDS`] 相同。
pub const EDIT_FIELDS: [&str; 18] = [
    "include",
    "exclude",
    "quality",
    "resolution",
    "effect",
    "sites",
    "filter_groups",
    "best_version",
    "best_version_full",
    "start_episode",
    "total_episode",
    "custom_words",
    "keyword",
    "search_interval",
    "state",
    "downloader",
    "save_path",
    "episode_group",
];

const COLUMNS: &str = "activity_key, event_id, kind, source, status, started_at, finished_at, \
                       counts::text AS counts, details::text AS details, tracking::text AS tracking";

/// 两张归属表都不引用当前活动行（Python `_activity_orphan_conditions`）。
const ORPHAN: &str = "NOT EXISTS (SELECT 1 FROM subscribe s WHERE s.activity_key = a.activity_key) \
     AND NOT EXISTS (SELECT 1 FROM subscribehistory h WHERE h.activity_key = a.activity_key)";

/// 一条业务活动（Python `SubscriptionActivity`）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SubscriptionActivity {
    /// 归属键，与订阅或完成历史的 `activity_key` 相同。
    pub activity_key: String,
    /// 事件标识（全表唯一）。
    pub event_id: String,
    /// 活动类型。
    pub kind: String,
    /// 触发来源。
    pub source: String,
    /// 运行或结束状态。
    pub status: String,
    /// 开始时间（UTC，毫秒）。
    pub started_at: String,
    /// 结束时间。
    pub finished_at: Option<String>,
    /// 分类计数。
    pub counts: Map<String, Value>,
    /// 明细。
    pub details: Map<String, Value>,
    /// 内部跟踪数据。
    pub tracking: Map<String, Value>,
}

impl SubscriptionActivity {
    fn from_row(row: &PgRow) -> SubscribeResult<Self> {
        let object = |column: &str| -> SubscribeResult<Map<String, Value>> {
            let text: String = row.try_get(column)?;
            match serde_json::from_str(&text) {
                Ok(Value::Object(map)) => Ok(map),
                Ok(_) => Err(SubscribeError::Json(format!("{column} 不是对象"))),
                Err(error) => Err(SubscribeError::Json(format!("{column}: {error}"))),
            }
        };
        Ok(Self {
            activity_key: row.try_get("activity_key")?,
            event_id: row.try_get("event_id")?,
            kind: row.try_get("kind")?,
            source: row.try_get("source")?,
            status: row.try_get("status")?,
            started_at: row.try_get("started_at")?,
            finished_at: row.try_get("finished_at")?,
            counts: object("counts")?,
            details: object("details")?,
            tracking: object("tracking")?,
        })
    }
}

/// Python `uuid4().hex`。
#[must_use]
pub fn new_hex() -> String {
    RandomOccurrence.next_hex()
}

/// 可排序的 UTC 活动时间，毫秒精度（Python `activity_time`）。
#[must_use]
pub fn activity_time(now: Timestamp) -> String {
    now.to_zoned_datetime(TimeZone::UTC)
        .strftime("%Y-%m-%dT%H:%M:%S%.3f+00:00")
        .to_string()
}

/// 构造创建、修改或完成事实（Python `lifecycle_activity`）。没有归属键，或给出 `old` 而没有可见字段变化时为
/// `None`；只有 `state` 变化时类型为 `status`。
#[must_use]
pub fn lifecycle_activity(
    activity_key: Option<&str>,
    current: &Map<String, Value>,
    kind: &str,
    old: Option<&Map<String, Value>>,
    now: Timestamp,
) -> Option<SubscriptionActivity> {
    let activity_key = activity_key.filter(|k| !k.is_empty())?;
    let field = |map: &Map<String, Value>, name: &str| map.get(name).cloned().unwrap_or_default();
    let mut kind = kind;
    let mut changes = Vec::new();
    if let Some(old) = old {
        let edited: Vec<&str> = EDIT_FIELDS
            .into_iter()
            .filter(|name| field(old, name) != field(current, name))
            .collect();
        if edited.is_empty() {
            return None;
        }
        kind = if edited == ["state"] {
            "status"
        } else {
            "updated"
        };
        changes = edited
            .into_iter()
            .map(|name| {
                json!({"field": name, "before": field(old, name), "after": field(current, name)})
            })
            .collect();
    }
    let rules: Map<String, Value> = RULE_FIELDS
        .into_iter()
        .map(|name| (name.to_owned(), field(current, name)))
        .collect();
    let time = activity_time(now);
    let mut details = Map::new();
    details.insert("changes".into(), Value::Array(changes));
    details.insert("rules".into(), Value::Object(rules));
    Some(SubscriptionActivity {
        activity_key: activity_key.to_owned(),
        event_id: new_hex(),
        source: if matches!(kind, "created" | "updated" | "status") {
            "user"
        } else {
            "system"
        }
        .to_owned(),
        kind: kind.to_owned(),
        status: "completed".to_owned(),
        started_at: time.clone(),
        finished_at: Some(time),
        details,
        ..SubscriptionActivity::default()
    })
}

/// 在订阅拥有的事务中暂存生命周期活动。
pub(crate) async fn stage_lifecycle(
    conn: &mut PgConnection,
    activity_key: Option<&str>,
    current: &Map<String, Value>,
    kind: &str,
    old: Option<&Map<String, Value>>,
    now: Timestamp,
) -> SubscribeResult<()> {
    match lifecycle_activity(activity_key, current, kind, old, now) {
        Some(event) => stage(conn, &event).await,
        None => Ok(()),
    }
}

/// 归属键是否仍被订阅或完成历史引用（Python `_has_owner`）。
async fn has_owner(conn: &mut PgConnection, activity_key: &str) -> SubscribeResult<bool> {
    if activity_key.is_empty() {
        return Ok(false);
    }
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM subscribe WHERE activity_key = $1) \
         OR EXISTS (SELECT 1 FROM subscribehistory WHERE activity_key = $1)",
    )
    .bind(activity_key)
    .fetch_one(conn)
    .await?)
}

/// 暂存仍有归属的活动（Python `stage`）；没有归属时跳过。
///
/// # Errors
///
/// 事件标识重复或数据库错误。
pub async fn stage(conn: &mut PgConnection, event: &SubscriptionActivity) -> SubscribeResult<()> {
    if !has_owner(conn, &event.activity_key).await? {
        return Ok(());
    }
    write(conn, event, "").await
}

/// 保存轮次快照（Python `save`）：没有归属时跳过迟到写入；同一事件已属于其他归属键时不覆盖。
///
/// # Errors
///
/// 数据库错误。
pub async fn save(conn: &mut PgConnection, event: &SubscriptionActivity) -> SubscribeResult<()> {
    if !has_owner(conn, &event.activity_key).await? {
        return Ok(());
    }
    let recorded: Option<Option<String>> =
        sqlx::query_scalar("SELECT activity_key FROM subscribeactivity WHERE event_id = $1")
            .bind(&event.event_id)
            .fetch_optional(&mut *conn)
            .await?;
    if let Some(owner) = recorded {
        if owner.as_ref() == Some(&event.activity_key) {
            overwrite(conn, event).await?;
        }
        return Ok(());
    }
    // 读取之后可能有另一连接写入同一事件：由唯一约束仲裁，归属相同时覆盖
    write(
        conn,
        event,
        " ON CONFLICT (event_id) DO UPDATE SET kind = EXCLUDED.kind, source = EXCLUDED.source, \
         status = EXCLUDED.status, started_at = EXCLUDED.started_at, \
         finished_at = EXCLUDED.finished_at, counts = EXCLUDED.counts, details = EXCLUDED.details, \
         tracking = EXCLUDED.tracking WHERE subscribeactivity.activity_key = EXCLUDED.activity_key",
    )
    .await
}

fn object_text(map: &Map<String, Value>) -> String {
    json_text(&Value::Object(map.clone()))
}

async fn overwrite(conn: &mut PgConnection, event: &SubscriptionActivity) -> SubscribeResult<()> {
    sqlx::query(
        "UPDATE subscribeactivity SET kind = $2, source = $3, status = $4, started_at = $5, \
         finished_at = $6, counts = $7::json, details = $8::json, tracking = $9::json \
         WHERE event_id = $1",
    )
    .bind(&event.event_id)
    .bind(&event.kind)
    .bind(&event.source)
    .bind(&event.status)
    .bind(&event.started_at)
    .bind(&event.finished_at)
    .bind(object_text(&event.counts))
    .bind(object_text(&event.details))
    .bind(object_text(&event.tracking))
    .execute(conn)
    .await?;
    Ok(())
}

async fn write(
    conn: &mut PgConnection,
    event: &SubscriptionActivity,
    conflict: &str,
) -> SubscribeResult<()> {
    let mut builder = QueryBuilder::new(
        "INSERT INTO subscribeactivity (activity_key, event_id, kind, source, status, started_at, \
         finished_at, counts, details, tracking) VALUES (",
    );
    for text in [
        &event.activity_key,
        &event.event_id,
        &event.kind,
        &event.source,
        &event.status,
        &event.started_at,
    ] {
        builder.push_bind(text.clone());
        builder.push(", ");
    }
    builder.push_bind(event.finished_at.clone());
    for map in [&event.counts, &event.details, &event.tracking] {
        builder.push(", ");
        builder.push_bind(object_text(map));
        builder.push("::json");
    }
    builder.push(")");
    builder.push(conflict);
    builder.build().execute(conn).await?;
    Ok(())
}

/// 读取归属键拥有的一条活动（Python `get`、`async_get`）。
///
/// # Errors
///
/// 数据库错误或 JSON 列无法解析。
pub async fn get(
    conn: &mut PgConnection,
    activity_key: &str,
    event_id: &str,
) -> SubscribeResult<Option<SubscriptionActivity>> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM subscribeactivity WHERE activity_key = $1 AND event_id = $2"
    )))
    .bind(activity_key)
    .bind(event_id)
    .fetch_optional(conn)
    .await?;
    row.as_ref().map(SubscriptionActivity::from_row).transpose()
}

/// 按事件标识读取（Python `get_event`），供队列结算使用。
///
/// # Errors
///
/// 同 [`get`]。
pub async fn get_event(
    conn: &mut PgConnection,
    event_id: &str,
) -> SubscribeResult<Option<SubscriptionActivity>> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM subscribeactivity WHERE event_id = $1"
    )))
    .bind(event_id)
    .fetch_optional(conn)
    .await?;
    row.as_ref().map(SubscriptionActivity::from_row).transpose()
}

/// 活动分页条件。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActivityQuery<'a> {
    /// 活动类型。
    pub kind: Option<&'a str>,
    /// 开始时间下界（含）。
    pub since: Option<&'a str>,
    /// 开始时间上界（不含）。
    pub until: Option<&'a str>,
    /// 上一页返回的游标（事件标识）；不属于该归属键时没有结果。
    pub before: Option<&'a str>,
}

/// 按递增行游标倒序读取一页活动（Python `page`）。
///
/// # Errors
///
/// 同 [`get`]。
pub async fn page(
    conn: &mut PgConnection,
    activity_key: &str,
    query: &ActivityQuery<'_>,
    limit: i64,
) -> SubscribeResult<Vec<SubscriptionActivity>> {
    let mut builder = QueryBuilder::new(format!(
        "SELECT {COLUMNS} FROM subscribeactivity WHERE activity_key = "
    ));
    builder.push_bind(activity_key.to_owned());
    for (prefix, value) in [
        (" AND kind = ", query.kind),
        (" AND started_at >= ", query.since),
        (" AND started_at < ", query.until),
    ] {
        if let Some(value) = value.filter(|v| !v.is_empty()) {
            builder.push(prefix);
            builder.push_bind(value.to_owned());
        }
    }
    if let Some(before) = query.before {
        builder.push(" AND id < (SELECT id FROM subscribeactivity WHERE activity_key = ");
        builder.push_bind(activity_key.to_owned());
        builder.push(" AND event_id = ");
        builder.push_bind(before.to_owned());
        builder.push(")");
    }
    builder.push(" ORDER BY id DESC LIMIT ");
    builder.push_bind(limit);
    let rows = builder.build().fetch_all(conn).await?;
    rows.iter().map(SubscriptionActivity::from_row).collect()
}

/// 读取活动的主体与目标（Python `list_accessible`、`get_accessible` 的公共参数）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActivityScope<'a> {
    /// 订阅或订阅历史主键。
    pub subscription_id: i64,
    /// 是否按订阅历史解释主键。
    pub history: bool,
    /// 当前用户名。
    pub username: &'a str,
    /// 是否管理员。
    pub is_superuser: bool,
}

/// 主体可访问的归属键：外层 `None` 表示不存在或无权访问。
async fn accessible_key(
    conn: &mut PgConnection,
    scope: &ActivityScope<'_>,
) -> SubscribeResult<Option<Option<String>>> {
    let owner = if scope.history {
        history::get(conn, scope.subscription_id)
            .await?
            .map(|r| (r.username, r.activity_key))
    } else {
        repository::get(conn, scope.subscription_id)
            .await?
            .map(|r| (r.username, r.activity_key))
    };
    Ok(owner
        .filter(|(username, _)| scope.is_superuser || username.as_deref() == Some(scope.username))
        .map(|(_, key)| key.filter(|k| !k.is_empty())))
}

/// 一页可访问的活动与下一页游标；订阅不存在或无权访问时为 `None`（Python `list_accessible`）。
///
/// # Errors
///
/// 同 [`get`]。
pub async fn list_accessible(
    conn: &mut PgConnection,
    scope: &ActivityScope<'_>,
    query: &ActivityQuery<'_>,
    limit: usize,
) -> SubscribeResult<Option<(Vec<SubscriptionActivity>, Option<String>)>> {
    let Some(key) = accessible_key(conn, scope).await? else {
        return Ok(None);
    };
    let Some(key) = key else {
        return Ok(Some((Vec::new(), None)));
    };
    let fetch = i64::try_from(limit).unwrap_or(i64::MAX).saturating_add(1);
    let mut rows = page(conn, &key, query, fetch).await?;
    let next = if rows.len() > limit {
        rows.truncate(limit);
        rows.last().map(|r| r.event_id.clone())
    } else {
        None
    };
    Ok(Some((rows, next)))
}

/// 单条可访问的活动（Python `get_accessible`）。
///
/// # Errors
///
/// 同 [`get`]。
pub async fn get_accessible(
    conn: &mut PgConnection,
    scope: &ActivityScope<'_>,
    event_id: &str,
) -> SubscribeResult<Option<SubscriptionActivity>> {
    match accessible_key(conn, scope).await? {
        Some(Some(key)) => get(conn, &key, event_id).await,
        _ => Ok(None),
    }
}

/// 回收一批归属键的活动（Python `reclaim_keys`）：只删除两张归属表都不再引用的。返回删除行数。
///
/// # Errors
///
/// 数据库错误。
pub async fn reclaim_keys(conn: &mut PgConnection, keys: &[String]) -> SubscribeResult<u64> {
    let keys: Vec<String> = keys.iter().filter(|k| !k.is_empty()).cloned().collect();
    if keys.is_empty() {
        return Ok(0);
    }
    Ok(sqlx::query(sqlx::AssertSqlSafe(format!(
        "DELETE FROM subscribeactivity a WHERE a.activity_key = ANY($1) AND {ORPHAN}"
    )))
    .bind(keys)
    .execute(conn)
    .await?
    .rows_affected())
}

/// 有界回收无归属活动（Python `reclaim_orphans`），返回删除行数。
///
/// # Errors
///
/// 数据库错误。
pub async fn reclaim_orphans(conn: &mut PgConnection, limit: i64) -> SubscribeResult<u64> {
    if limit <= 0 {
        return Ok(0);
    }
    let keys: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT DISTINCT a.activity_key FROM subscribeactivity a WHERE {ORPHAN} LIMIT $1"
    )))
    .bind(limit)
    .fetch_all(&mut *conn)
    .await?;
    if keys.is_empty() {
        return Ok(0);
    }
    Ok(sqlx::query(sqlx::AssertSqlSafe(format!(
        "DELETE FROM subscribeactivity a WHERE a.id IN (SELECT id FROM subscribeactivity \
         WHERE activity_key = ANY($1) ORDER BY activity_key, started_at, id LIMIT $2) AND {ORPHAN}"
    )))
    .bind(keys)
    .bind(limit)
    .execute(conn)
    .await?
    .rows_affected())
}
