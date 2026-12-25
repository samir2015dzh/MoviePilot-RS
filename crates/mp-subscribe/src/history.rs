//! `subscribehistory` 表仓储（Python `app/db/oper/subscribehistory.py` 与
//! `SessionSubscriptionHistoryRepository`）。

use jiff::Timestamp;
use mp_runtime::clock::format_local;
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, Postgres, QueryBuilder};

use crate::activity;
use crate::error::{SubscribeError, SubscribeResult};
use crate::model::{
    HISTORY_COLUMNS, Kind, SubscriptionHistoryPatch, SubscriptionHistorySnapshot,
    SubscriptionIdentity, history_field, select_list,
};
use crate::repository::{lock_for_completion, normalize_identity_columns};
use crate::sql::{self, Conditions, push_page};

fn select() -> QueryBuilder<Postgres> {
    QueryBuilder::new(format!(
        "SELECT {} FROM subscribehistory",
        select_list(HISTORY_COLUMNS)
    ))
}

async fn fetch(
    conn: &mut PgConnection,
    mut builder: QueryBuilder<Postgres>,
) -> SubscribeResult<Vec<SubscriptionHistorySnapshot>> {
    let rows = builder.build().fetch_all(conn).await?;
    rows.iter()
        .map(SubscriptionHistorySnapshot::from_row)
        .collect()
}

/// 按主键读取。
///
/// # Errors
///
/// 数据库错误或 JSON 列无法解析。
pub async fn get(
    conn: &mut PgConnection,
    history_id: i64,
) -> SubscribeResult<Option<SubscriptionHistorySnapshot>> {
    let mut builder = select();
    Conditions::new().int(&mut builder, "id", history_id);
    Ok(fetch(conn, builder).await?.into_iter().next())
}

/// 取得行锁并读取；行不存在时为 `None`。
///
/// # Errors
///
/// 同 [`get`]。
pub async fn lock(
    conn: &mut PgConnection,
    history_id: i64,
) -> SubscribeResult<Option<SubscriptionHistorySnapshot>> {
    let mut builder = select();
    Conditions::new().int(&mut builder, "id", history_id);
    builder.push(" FOR UPDATE");
    Ok(fetch(conn, builder).await?.into_iter().next())
}

fn push_scope(builder: &mut QueryBuilder<Postgres>, media_type: &str, username: Option<&str>) {
    let mut conditions = Conditions::new();
    conditions.text(builder, "type", Some(media_type));
    if let Some(username) = username {
        conditions.text(builder, "username", Some(username));
    }
}

/// 按类型与可选用户分页读取，完成时间新的在前（Python `async_list_by_type`、
/// `async_list_by_type_and_username`）；同一时间按主键倒序（Python 未规定次序）。用户名为空串时没有结果。
///
/// # Errors
///
/// 同 [`get`]。
pub async fn list(
    conn: &mut PgConnection,
    media_type: &str,
    username: Option<&str>,
    page: i64,
    count: i64,
) -> SubscribeResult<Vec<SubscriptionHistorySnapshot>> {
    if username == Some("") {
        return Ok(Vec::new());
    }
    let mut builder = select();
    push_scope(&mut builder, media_type, username);
    builder.push(" ORDER BY date DESC, id DESC");
    push_page(&mut builder, Some(page), Some(count));
    fetch(conn, builder).await
}

/// 与 [`list`] 相同范围的总数。
///
/// # Errors
///
/// 数据库错误。
pub async fn count(
    conn: &mut PgConnection,
    media_type: &str,
    username: Option<&str>,
) -> SubscribeResult<i64> {
    if username == Some("") {
        return Ok(0);
    }
    let mut builder = QueryBuilder::new("SELECT count(*) FROM subscribehistory");
    push_scope(&mut builder, media_type, username);
    sql::count(conn, builder).await
}

/// 媒体身份是否已有完成历史（Python `exists`）：季号为 `None` 时不限，剧集组精确比较。
///
/// # Errors
///
/// 数据库错误。
pub async fn exists(
    conn: &mut PgConnection,
    identity: &SubscriptionIdentity,
) -> SubscribeResult<bool> {
    let media_id = mp_recognize::identity::py_strip(&identity.media_id);
    if identity.media_source.is_empty() || media_id.is_empty() {
        return Ok(false);
    }
    let mut builder = QueryBuilder::new("SELECT count(*) FROM subscribehistory");
    let mut conditions = Conditions::new();
    conditions.text(&mut builder, "media_source", Some(&identity.media_source));
    conditions.text(&mut builder, "media_id", Some(media_id));
    if let Some(season) = identity.season {
        conditions.int(&mut builder, "season", season);
    }
    conditions.text(
        &mut builder,
        "episode_group",
        identity.episode_group.as_deref(),
    );
    Ok(sql::count(conn, builder).await? > 0)
}

/// 历史行：完成时间取当前本地时间，补模型默认值。整数开关省略或为 `None` 时取 0；
/// `filter_groups` 只在省略时取空列表，显式 `None` 照写（`SQLAlchemy` ORM 插入语义）。
fn insert_values(patch: &SubscriptionHistoryPatch, now: Timestamp) -> Map<String, Value> {
    let mut values = patch.values().clone();
    let flags = ["best_version", "best_version_full", "search_imdbid"];
    sql::normalize_flags(&mut values, &flags);
    values.insert("date".into(), Value::from(format_local(now)));
    for flag in flags {
        let slot = values.entry(flag).or_insert(Value::Null);
        if slot.is_null() {
            *slot = json!(0);
        }
    }
    values.entry("filter_groups").or_insert_with(|| json!([]));
    if let Some(columns) = normalize_identity_columns("SubscribeHistory", &values) {
        for (name, value) in columns {
            values.insert(name.to_owned(), value);
        }
    }
    values
}

/// 锁定并校验订阅后，在同一事务暂存完成历史与 `completed` 活动（Python `stage_history`）。
///
/// # Errors
///
/// 订阅已删除或活动归属键已变化时返回 [`SubscribeError::CompletionConflict`]；其余为数据库错误。
pub async fn stage_completion(
    conn: &mut PgConnection,
    subscribe_id: i64,
    patch: &SubscriptionHistoryPatch,
    now: Timestamp,
) -> SubscribeResult<i64> {
    let activity_key = patch.values().get("activity_key").and_then(Value::as_str);
    if !lock_for_completion(conn, subscribe_id, activity_key).await? {
        return Err(SubscribeError::CompletionConflict(subscribe_id));
    }
    let values = insert_values(patch, now);
    let mut rows: Vec<(String, Kind, Value)> = values
        .into_iter()
        .filter_map(|(name, value)| history_field(&name).map(|kind| (name, kind, value)))
        .collect();
    let owner: Option<String> =
        sqlx::query_scalar("SELECT owner_identity FROM subscribe WHERE id = $1")
            .bind(subscribe_id)
            .fetch_optional(&mut *conn)
            .await?
            .flatten();
    rows.push(("owner_identity".into(), Kind::Text, Value::from(owner)));
    let mut builder = sql::insert_builder("subscribehistory", &rows)?;
    builder.push(" RETURNING id");
    let id: i32 = builder.build_query_scalar().fetch_one(&mut *conn).await?;
    // 活动里的规则取完成快照本身的值，不含历史表补的默认值
    activity::stage_lifecycle(conn, activity_key, patch.values(), "completed", None, now).await?;
    Ok(i64::from(id))
}

/// 删除历史并回收不再归属的活动；行不存在时无动作。
///
/// # Errors
///
/// 数据库错误。
pub async fn stage_delete(conn: &mut PgConnection, history_id: i64) -> SubscribeResult<()> {
    let activity_key: Option<Option<String>> =
        sqlx::query_scalar("DELETE FROM subscribehistory WHERE id = $1 RETURNING activity_key")
            .bind(history_id)
            .fetch_optional(&mut *conn)
            .await?;
    if let Some(activity_key) = activity_key {
        activity::reclaim_keys(conn, activity_key.as_slice()).await?;
    }
    Ok(())
}
