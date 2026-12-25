//! `subscribe` 表仓储（Python `app/db/oper/subscribe.py`、`app/db/models/subscribe.py` 与
//! `app/db/adapters/subscription.py` 的 `SessionSubscriptionRepository`）。
//!
//! 每个函数接收调用方的连接，事务边界由调用方决定。新增、修改与删除在同一事务里暂存或回收活动。
//!
//! 修改与删除先取得行锁再读取当前值（[`lock`]），使并发的修改、完成与删除串行生效；Python 的修改不加锁，
//! 并发删除时抛出 `StaleDataError`，并发修改时以先读到的旧值推导。

use jiff::Timestamp;
use mp_media::text::truthy;
use mp_runtime::clock::format_local;
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, Postgres, QueryBuilder};

use mp_meta::identity::MUSIC_TYPE;

use crate::activity::{self, new_hex};
use crate::error::{SubscribeError, SubscribeResult};
use crate::model::{
    Kind, SUBSCRIPTION_COLUMNS, SubscriptionIdentity, SubscriptionPatch, SubscriptionSnapshot,
    select_list, subscription_field,
};
use crate::sql::{self, Conditions, push_assign, push_page};

/// 整型开关列（Python `INTEGER_FLAG_FIELDS`）。
const FLAG_FIELDS: [&str; 4] = [
    "best_version",
    "best_version_full",
    "search_imdbid",
    "manual_total_episode",
];

/// 构成唯一身份的字段（官方版 `subscription_identity_key`）。末尾的 `music_type` 在 Rust 版里总是空，仍占一位：
/// 键与官方版逐字节相同，接管后才认得出已有的订阅，退回去时也不会重复。
const IDENTITY_FIELDS: [&str; 7] = [
    "username",
    "type",
    "media_source",
    "media_id",
    "season",
    "episode_group",
    "music_type",
];

/// 用户名对应的不变账号身份（官方版迁移 `62c91ad8b057` 的规则）：查不到，或有重名账号时为 `None`。
///
/// # Errors
///
/// 数据库错误。
pub async fn owner_identity(
    conn: &mut PgConnection,
    username: Option<&str>,
) -> Result<Option<String>, sqlx::Error> {
    let Some(username) = username.filter(|name| !name.is_empty()) else {
        return Ok(None);
    };
    let found: Option<Option<String>> = sqlx::query_scalar(
        "SELECT min(notification_identity) FROM \"user\" WHERE name = $1 HAVING count(*) = 1",
    )
    .bind(username)
    .fetch_optional(conn)
    .await?;
    Ok(found.flatten().filter(|identity| !identity.is_empty()))
}

/// 由规范化字段生成数据库唯一身份键；身份不完整，或没有账号归属且用户名为空串（显式跳过查重）时为 `None`。
///
/// 有 `owner_identity` 时以它代替用户名。
#[must_use]
pub fn identity_key(values: &Map<String, Value>) -> Option<String> {
    if ["media_source", "media_id", "type"]
        .iter()
        .any(|field| !truthy(values.get(*field)))
    {
        return None;
    }
    let owner = values.get("owner_identity").filter(|v| truthy(Some(v)));
    if owner.is_none() && values.get("username").and_then(Value::as_str) == Some("") {
        return None;
    }
    let mut identity: Vec<Value> = IDENTITY_FIELDS
        .iter()
        .map(|field| values.get(*field).cloned().unwrap_or(Value::Null))
        .collect();
    if let Some(owner) = owner {
        identity[0] = json!({ "account": owner });
    }
    let text = Value::Array(identity).to_string();
    Some(mp_outbox::sha256_hex(text.as_bytes()))
}

fn select() -> QueryBuilder<Postgres> {
    QueryBuilder::new(format!(
        "SELECT {} FROM subscribe",
        select_list(SUBSCRIPTION_COLUMNS)
    ))
}

async fn fetch(
    conn: &mut PgConnection,
    mut builder: QueryBuilder<Postgres>,
) -> SubscribeResult<Vec<SubscriptionSnapshot>> {
    let rows = builder.build().fetch_all(conn).await?;
    rows.iter().map(SubscriptionSnapshot::from_row).collect()
}

async fn fetch_first(
    conn: &mut PgConnection,
    builder: QueryBuilder<Postgres>,
) -> SubscribeResult<Option<SubscriptionSnapshot>> {
    Ok(fetch(conn, builder).await?.into_iter().next())
}

// ---------------------------------------------------------------------------
// 查询
// ---------------------------------------------------------------------------

/// 按主键读取。
///
/// # Errors
///
/// 数据库错误或 JSON 列无法解析。
pub async fn get(
    conn: &mut PgConnection,
    subscribe_id: i64,
) -> SubscribeResult<Option<SubscriptionSnapshot>> {
    let mut builder = select();
    Conditions::new().int(&mut builder, "id", subscribe_id);
    fetch_first(conn, builder).await
}

/// 取得行锁并读取当前值（Python `_lock_subscription`）；行不存在（含等锁期间被删除）时为 `None`。
///
/// # Errors
///
/// 同 [`get`]。
pub async fn lock(
    conn: &mut PgConnection,
    subscribe_id: i64,
) -> SubscribeResult<Option<SubscriptionSnapshot>> {
    let mut builder = select();
    Conditions::new().int(&mut builder, "id", subscribe_id);
    builder.push(" FOR UPDATE");
    fetch_first(conn, builder).await
}

/// 身份条件（Python `_identity_condition`）：来源为空或标识为空白时不匹配任何订阅。
fn identity_conditions(
    builder: &mut QueryBuilder<Postgres>,
    media_source: &str,
    media_id: &str,
) -> Option<Conditions> {
    let media_id = mp_recognize::identity::py_strip(media_id);
    if media_source.is_empty() || media_id.is_empty() {
        return None;
    }
    let mut conditions = Conditions::new();
    conditions.text(builder, "media_source", Some(media_source));
    conditions.text(builder, "media_id", Some(media_id));
    Some(conditions)
}

/// 按身份查重（Python `SubscribeOper._exists`）。`username` 为空串时跳过查重，非空时只查该用户，`None` 不限；
/// 类型与季号为 `None` 时不限，剧集组总是精确比较（`None` 只匹配默认剧集组）。
///
/// # Errors
///
/// 同 [`get`]。
pub async fn find_existing(
    conn: &mut PgConnection,
    identity: &SubscriptionIdentity,
    username: Option<&str>,
) -> SubscribeResult<Option<SubscriptionSnapshot>> {
    if username == Some("") {
        return Ok(None);
    }
    let mut builder = select();
    let Some(mut conditions) =
        identity_conditions(&mut builder, &identity.media_source, &identity.media_id)
    else {
        return Ok(None);
    };
    if let Some(username) = username {
        conditions.text(&mut builder, "username", Some(username));
    }
    if let Some(media_type) = identity.media_type.as_deref() {
        conditions.text(&mut builder, "type", Some(media_type));
    }
    if let Some(season) = identity.season {
        conditions.int(&mut builder, "season", season);
    }
    conditions.text(
        &mut builder,
        "episode_group",
        identity.episode_group.as_deref(),
    );
    builder.push(" ORDER BY id LIMIT 1");
    fetch_first(conn, builder).await
}

/// 完整媒体身份是否已有订阅（Python `exists`，不限用户）。
///
/// # Errors
///
/// 同 [`get`]。
pub async fn exists(
    conn: &mut PgConnection,
    identity: &SubscriptionIdentity,
) -> SubscribeResult<bool> {
    Ok(find_existing(conn, identity, None).await?.is_some())
}

/// 按来源身份读取订阅（Python `get_by`）：类型必填，季号为 `None` 时不限。
///
/// # Errors
///
/// 同 [`get`]。
pub async fn get_by(
    conn: &mut PgConnection,
    identity: &SubscriptionIdentity,
) -> SubscribeResult<Option<SubscriptionSnapshot>> {
    if identity.media_type.is_none() {
        return Ok(None);
    }
    find_existing(conn, identity, None).await
}

/// 列表筛选。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubscriptionFilter<'a> {
    /// 状态，逗号分隔多个。
    pub state: Option<&'a str>,
    /// 订阅用户；空串按不限处理。
    pub username: Option<&'a str>,
    /// 媒体类型。
    pub media_type: Option<&'a str>,
}

fn push_filter(builder: &mut QueryBuilder<Postgres>, filter: &SubscriptionFilter<'_>) {
    let mut conditions = Conditions::new();
    if let Some(state) = filter.state.filter(|s| !s.is_empty()) {
        conditions.any(
            builder,
            "state",
            state.split(',').map(str::to_owned).collect(),
        );
    }
    if let Some(username) = filter.username.filter(|s| !s.is_empty()) {
        conditions.text(builder, "username", Some(username));
    }
    if let Some(media_type) = filter.media_type.filter(|s| !s.is_empty()) {
        conditions.text(builder, "type", Some(media_type));
    }
}

/// 官方版的音乐订阅：Rust 版不搜索、不匹配也不更新它们，行原样保留。
#[must_use]
pub fn is_music(subscribe: &SubscriptionSnapshot) -> bool {
    subscribe.media_type.as_deref() == Some(MUSIC_TYPE)
}

/// 按筛选与可选窗口读取，按主键排序（Python `async_list`）。
///
/// # Errors
///
/// 同 [`get`]。
pub async fn list(
    conn: &mut PgConnection,
    filter: &SubscriptionFilter<'_>,
    page: Option<i64>,
    count: Option<i64>,
) -> SubscribeResult<Vec<SubscriptionSnapshot>> {
    let mut builder = select();
    push_filter(&mut builder, filter);
    builder.push(" ORDER BY id");
    push_page(&mut builder, page, count);
    fetch(conn, builder).await
}

/// 按用户读取（Python `async_list_by_username`）：用户精确匹配，状态按单值比较。
///
/// # Errors
///
/// 同 [`get`]。
pub async fn list_by_username(
    conn: &mut PgConnection,
    username: &str,
    state: Option<&str>,
    media_type: Option<&str>,
    page: Option<i64>,
    count: Option<i64>,
) -> SubscribeResult<Vec<SubscriptionSnapshot>> {
    let mut builder = select();
    let mut conditions = Conditions::new();
    conditions.text(&mut builder, "username", Some(username));
    if let Some(state) = state.filter(|s| !s.is_empty()) {
        conditions.text(&mut builder, "state", Some(state));
    }
    if let Some(media_type) = media_type.filter(|s| !s.is_empty()) {
        conditions.text(&mut builder, "type", Some(media_type));
    }
    builder.push(" ORDER BY id");
    push_page(&mut builder, page, count);
    fetch(conn, builder).await
}

/// 与 [`list`] 相同筛选的数量（Python `async_count`）。
///
/// # Errors
///
/// 数据库错误。
pub async fn count(
    conn: &mut PgConnection,
    filter: &SubscriptionFilter<'_>,
) -> SubscribeResult<i64> {
    let mut builder = QueryBuilder::new("SELECT count(*) FROM subscribe");
    push_filter(&mut builder, filter);
    sql::count(conn, builder).await
}

/// 按媒体身份读取全部季的订阅，按主键排序（Python 不排序）。
///
/// # Errors
///
/// 同 [`get`]。
pub async fn list_by_media_identity(
    conn: &mut PgConnection,
    media_source: &str,
    media_id: &str,
) -> SubscribeResult<Vec<SubscriptionSnapshot>> {
    let mut builder = select();
    if identity_conditions(&mut builder, media_source, media_id).is_none() {
        return Ok(Vec::new());
    }
    builder.push(" ORDER BY id");
    fetch(conn, builder).await
}

/// 按媒体身份与可选季号锁定订阅，按主键顺序加锁（批量删除的候选）。
///
/// # Errors
///
/// 同 [`get`]。
pub async fn lock_by_media_identity(
    conn: &mut PgConnection,
    media_source: &str,
    media_id: &str,
    season: Option<i64>,
) -> SubscribeResult<Vec<SubscriptionSnapshot>> {
    let mut builder = select();
    let Some(mut conditions) = identity_conditions(&mut builder, media_source, media_id) else {
        return Ok(Vec::new());
    };
    if let Some(season) = season {
        conditions.int(&mut builder, "season", season);
    }
    builder.push(" ORDER BY id FOR UPDATE");
    fetch(conn, builder).await
}

/// 按标题与可选季号读取，按主键排序（Python 不排序）。
///
/// # Errors
///
/// 同 [`get`]。
pub async fn list_by_title(
    conn: &mut PgConnection,
    title: &str,
    season: Option<i64>,
) -> SubscribeResult<Vec<SubscriptionSnapshot>> {
    let mut builder = select();
    let mut conditions = Conditions::new();
    conditions.text(&mut builder, "name", Some(title));
    if let Some(season) = season {
        conditions.int(&mut builder, "season", season);
    }
    builder.push(" ORDER BY id");
    fetch(conn, builder).await
}

/// 最近若干天内创建的指定类型订阅（Python `list_by_type`，含窗口起点）。
///
/// # Errors
///
/// 同 [`get`]。
pub async fn list_by_type(
    conn: &mut PgConnection,
    media_type: &str,
    days: i64,
    now: Timestamp,
) -> SubscribeResult<Vec<SubscriptionSnapshot>> {
    let start = now
        .checked_sub(jiff::SignedDuration::from_hours(days.saturating_mul(24)))
        .unwrap_or(Timestamp::MIN);
    let mut builder = select();
    let mut conditions = Conditions::new();
    conditions.text(&mut builder, "type", Some(media_type));
    conditions.compare(&mut builder, "date >= ", &format_local(start));
    builder.push(" ORDER BY id");
    fetch(conn, builder).await
}

/// 某一范围内可搜索的订阅主键（Python `list_search_ids`）；`username` 为 `None` 时不限用户，
/// 此时状态可逗号分隔。
///
/// # Errors
///
/// 同 [`get`]。
pub async fn list_search_ids(
    conn: &mut PgConnection,
    username: Option<&str>,
    state: &str,
    media_type: Option<&str>,
) -> SubscribeResult<Vec<i64>> {
    let rows = if let Some(username) = username {
        list_by_username(conn, username, Some(state), media_type, None, None).await?
    } else {
        let filter = SubscriptionFilter {
            state: Some(state),
            ..SubscriptionFilter::default()
        };
        list(conn, &filter, None, None).await?
    };
    Ok(rows
        .into_iter()
        .filter(|r| !is_music(r))
        .filter(|r| r.id != 0 && (media_type.is_none() || r.media_type.as_deref() == media_type))
        .map(|r| r.id)
        .collect())
}

/// 锁定全部订阅，供跨表规则组引用事务重写（Python `list_for_reference_rewrite`）。
///
/// # Errors
///
/// 同 [`get`]。
pub async fn list_for_reference_rewrite(
    conn: &mut PgConnection,
) -> SubscribeResult<Vec<SubscriptionSnapshot>> {
    let mut builder = select();
    builder.push(" ORDER BY id FOR UPDATE");
    fetch(conn, builder).await
}

// ---------------------------------------------------------------------------
// 写入
// ---------------------------------------------------------------------------

/// 新增暂存结果（Python `SubscriptionWriteResult`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedSubscription {
    /// 新建或已存在的订阅主键。
    pub subscribe_id: i64,
    /// 结果说明。
    pub message: &'static str,
    /// 是否实际新建。
    pub created: bool,
}

/// 新增行：白名单字段加建库时间、身份键与模型默认值（Python `_persistable` 与列 `default`）。
/// 默认值只补省略的字段，显式 `None` 照写。
fn insert_values(
    patch: &SubscriptionPatch,
    owner: Option<String>,
    now: Timestamp,
) -> Vec<(String, Kind, Value)> {
    let mut values = patch.values().clone();
    sql::normalize_flags(&mut values, &FLAG_FIELDS);
    if let Some(Value::Number(year)) = values.get("year") {
        let year = year.to_string();
        values.insert("year".into(), Value::from(year));
    }
    let search_imdbid = i64::from(truthy(values.get("search_imdbid")));
    values.insert("search_imdbid".into(), Value::from(search_imdbid));
    values.insert("date".into(), Value::from(format_local(now)));
    for (field, default) in [
        ("state", json!("N")),
        ("sites", json!([])),
        ("best_version", json!(0)),
        ("best_version_full", json!(0)),
        ("manual_total_episode", json!(0)),
        ("filter_groups", json!([])),
    ] {
        values.entry(field).or_insert(default);
    }
    if let Some(owner) = &owner {
        values.insert("owner_identity".into(), Value::from(owner.as_str()));
    }
    let key = identity_key(&values);
    let mut rows: Vec<(String, Kind, Value)> = values
        .into_iter()
        .filter_map(|(name, value)| subscription_field(&name).map(|kind| (name, kind, value)))
        .collect();
    rows.push(("identity_key".into(), Kind::Text, Value::from(key)));
    rows.push(("activity_key".into(), Kind::Text, Value::from(new_hex())));
    rows.push(("owner_identity".into(), Kind::Text, Value::from(owner)));
    rows
}

/// 暂存新增订阅（Python `async_stage_add`）：先按身份查重，再以数据库唯一身份键仲裁并发新增；
/// 实际新建时在同一事务暂存 `created` 活动。
///
/// # Errors
///
/// 字段类型不符、约束冲突或数据库错误。
pub async fn stage_add(
    conn: &mut PgConnection,
    identity: &SubscriptionIdentity,
    patch: &SubscriptionPatch,
    username: Option<&str>,
    now: Timestamp,
) -> SubscribeResult<StagedSubscription> {
    let mut identity = identity.clone();
    if identity.media_type.as_deref().is_none_or(str::is_empty) {
        identity.media_type = patch
            .values()
            .get("type")
            .and_then(Value::as_str)
            .map(str::to_owned);
    }
    let existing = |subscribe_id| StagedSubscription {
        subscribe_id,
        message: "订阅已存在",
        created: false,
    };
    if let Some(found) = find_existing(conn, &identity, username).await? {
        return Ok(existing(found.id));
    }
    let owner =
        owner_identity(conn, patch.values().get("username").and_then(Value::as_str)).await?;
    let values = insert_values(patch, owner, now);
    let mut builder = sql::insert_builder("subscribe", &values)?;
    builder.push(" ON CONFLICT (identity_key) DO NOTHING RETURNING id");
    let inserted: Option<i32> = builder
        .build_query_scalar()
        .fetch_optional(&mut *conn)
        .await?;
    let Some(inserted) = inserted else {
        let key = values
            .iter()
            .find(|(name, _, _)| name == "identity_key")
            .and_then(|(_, _, value)| value.as_str());
        let id: Option<i32> =
            sqlx::query_scalar("SELECT id FROM subscribe WHERE identity_key = $1")
                .bind(key)
                .fetch_optional(&mut *conn)
                .await?;
        return id
            .map(|id| existing(i64::from(id)))
            .ok_or(SubscribeError::ArbitrationLost);
    };
    let subscribe_id = i64::from(inserted);
    if let Some(snapshot) = get(conn, subscribe_id).await? {
        activity::stage_lifecycle(
            conn,
            snapshot.activity_key.as_deref(),
            &snapshot.to_dict(),
            "created",
            None,
            now,
        )
        .await?;
    }
    Ok(StagedSubscription {
        subscribe_id,
        message: "新增订阅成功",
        created: true,
    })
}

/// 写库前归一媒体身份（Python 映射器事件 `_normalize_identity`）：半对、非法或零值身份清空两列。
pub(crate) fn normalize_identity_columns(
    table: &str,
    merged: &Map<String, Value>,
) -> Option<[(&'static str, Value); 2]> {
    let source = merged.get("media_source").filter(|v| !v.is_null());
    let media_id = merged.get("media_id").filter(|v| !v.is_null());
    if source.is_none() && media_id.is_none() {
        return None;
    }
    let resolved = mp_recognize::identity::resolve_values(source, media_id);
    if resolved.is_none() {
        tracing::warn!(
            "{table} 的媒体身份不成对，已清空：media_source={source:?}, media_id={media_id:?}"
        );
    }
    let (source, media_id) = resolved.unzip();
    Some([
        ("media_source", Value::from(source)),
        ("media_id", Value::from(media_id)),
    ])
}

/// 暂存修改并返回事务内快照（Python `async_stage_update`）。`current` 为 [`lock`] 取得的当前行。
///
/// 唯一身份键只在身份字段真正变化时重算，保留迁移留下的旧重复记录；字段有可见变化时在同一事务暂存
/// `updated` 或 `status` 活动。
///
/// # Errors
///
/// 目标身份已属于另一订阅时返回 [`SubscribeError::IdentityConflict`]（调用方须回滚）；其余为类型不符或数据库错误。
pub async fn stage_update(
    conn: &mut PgConnection,
    current: &SubscriptionSnapshot,
    patch: &SubscriptionPatch,
    now: Timestamp,
) -> SubscribeResult<Option<SubscriptionSnapshot>> {
    let old = current.to_dict();
    let mut values = patch.values().clone();
    sql::normalize_flags(&mut values, &FLAG_FIELDS);
    if values.is_empty() {
        return Ok(Some(current.clone()));
    }
    let mut merged = old.clone();
    merged.extend(values.clone());
    if let Some(columns) = normalize_identity_columns("Subscribe", &merged) {
        for (name, value) in columns {
            if merged.get(name) != Some(&value) {
                values.insert(name.to_owned(), value.clone());
                merged.insert(name.to_owned(), value);
            }
        }
    }
    let mut builder = QueryBuilder::new("UPDATE subscribe SET ");
    for (index, (name, value)) in values.iter().enumerate() {
        if index > 0 {
            builder.push(", ");
        }
        let kind = subscription_field(name).unwrap_or(Kind::Text);
        push_assign(&mut builder, name, kind, value)?;
    }
    if IDENTITY_FIELDS
        .iter()
        .any(|field| old.get(*field) != merged.get(*field))
    {
        let (mut owner, music_type): (Option<String>, Option<String>) =
            sqlx::query_as("SELECT owner_identity, music_type FROM subscribe WHERE id = $1")
                .bind(current.id)
                .fetch_optional(&mut *conn)
                .await?
                .unwrap_or_default();
        if old.get("username") != merged.get("username") {
            let username = merged.get("username").and_then(Value::as_str);
            owner = owner_identity(conn, username).await?;
            builder.push(", owner_identity = ");
            builder.push_bind(owner.clone());
        }
        merged.insert("owner_identity".into(), Value::from(owner));
        merged.insert("music_type".into(), Value::from(music_type));
        builder.push(", identity_key = ");
        builder.push_bind(identity_key(&merged));
    }
    builder.push(" WHERE id = ");
    builder.push_bind(current.id);
    builder.push(format!(" RETURNING {}", select_list(SUBSCRIPTION_COLUMNS)));
    let row = builder
        .build()
        .fetch_optional(&mut *conn)
        .await
        .map_err(|error| {
            if error
                .as_database_error()
                .and_then(sqlx::error::DatabaseError::constraint)
                .is_some_and(|name| name.contains("identity_key"))
            {
                SubscribeError::IdentityConflict
            } else {
                SubscribeError::Db(error)
            }
        })?;
    let Some(row) = row else { return Ok(None) };
    let updated = SubscriptionSnapshot::from_row(&row)?;
    activity::stage_lifecycle(
        conn,
        updated.activity_key.as_deref(),
        &updated.to_dict(),
        "updated",
        Some(&old),
        now,
    )
    .await?;
    Ok(Some(updated))
}

/// 删除订阅并回收不再归属的活动（Python `_stage_delete_with_activity`）；行不存在时无动作。
///
/// # Errors
///
/// 数据库错误。
pub async fn stage_delete(conn: &mut PgConnection, subscribe_id: i64) -> SubscribeResult<()> {
    let activity_key: Option<Option<String>> =
        sqlx::query_scalar("SELECT activity_key FROM subscribe WHERE id = $1 FOR UPDATE")
            .bind(subscribe_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some(activity_key) = activity_key else {
        return Ok(());
    };
    sqlx::query("DELETE FROM subscribe WHERE id = $1")
        .bind(subscribe_id)
        .execute(&mut *conn)
        .await?;
    activity::reclaim_keys(conn, activity_key.as_slice()).await?;
    Ok(())
}

/// 用行锁串行化完成与删除（Python `lock_for_completion`）：订阅仍存在且活动归属键与完成快照一致时为真。
///
/// # Errors
///
/// 数据库错误。
pub async fn lock_for_completion(
    conn: &mut PgConnection,
    subscribe_id: i64,
    activity_key: Option<&str>,
) -> SubscribeResult<bool> {
    let locked: Option<Option<String>> =
        sqlx::query_scalar("SELECT activity_key FROM subscribe WHERE id = $1 FOR UPDATE")
            .bind(subscribe_id)
            .fetch_optional(conn)
            .await?;
    Ok(locked.is_some_and(|key| key.as_deref() == activity_key))
}
